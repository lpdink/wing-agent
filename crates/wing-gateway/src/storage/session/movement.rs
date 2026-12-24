use std::{
    cell::Cell,
    fs,
    io::{Read, Write},
    path::{Path, PathBuf},
    sync::atomic::Ordering,
};

use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fmt::Write as _;
use uuid::Uuid;

use crate::boundary::storage::{StorageArea, StoredSession};
use crate::boundary::{CancellationToken, GatewayError, Result, ResultStream};

use super::{
    ArchiveEntry, State, Store, append, archive, archive_index, archive_move_error, archive_title,
    content_on_disk, disk, missing, scan, write_uncertain,
};

pub(super) const JOURNAL: &str = ".wing-moves";
const FORMAT: &str = "wing-move-v1:";
const NEXT: &[u8] = b"next:";
const FRAME_HEADER: usize = NEXT.len() + 18;
// Keep the replay window bounded. A checkpoint atomically installs a fresh journal inode.
const JOURNAL_CHECKPOINT: usize = 4096;

fn confirmation(digest: &str) -> String {
    format!("\ncommitted:{digest}\n")
}

fn abortion(digest: &str) -> String {
    format!("\naborted:{digest}\n")
}

fn checksum(payload: &[u8]) -> String {
    let mut digest = String::with_capacity(64);
    for byte in Sha256::digest(payload) {
        write!(digest, "{byte:02x}").expect("write to string");
    }
    digest
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum MoveDirection {
    Archive,
    Restore,
}

impl MoveDirection {
    fn from(self) -> StorageArea {
        match self {
            Self::Archive => StorageArea::Live,
            Self::Restore => StorageArea::Archived,
        }
    }

    fn to(self) -> StorageArea {
        match self {
            Self::Archive => StorageArea::Archived,
            Self::Restore => StorageArea::Live,
        }
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct MoveReceipt {
    id: String,
    operation: Uuid,
    direction: MoveDirection,
    source_generation: u64,
    identity: String,
    legacy: bool,
    #[serde(default)]
    had_publication: bool,
    index: Option<ArchiveEntry>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    restore_at: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    automatic: bool,
}

impl MoveReceipt {
    pub fn id(&self) -> &str {
        &self.id
    }
    pub fn operation(&self) -> Uuid {
        self.operation
    }
    pub fn direction(&self) -> MoveDirection {
        self.direction
    }
    pub(super) fn archive_entry(&self) -> Option<ArchiveEntry> {
        self.index.clone()
    }
    pub fn is_legacy(&self) -> bool {
        self.legacy
    }
    pub fn is_automatic(&self) -> bool {
        self.automatic
    }
    pub fn restore_at(&self) -> Option<&str> {
        self.restore_at.as_deref()
    }
    pub fn source_generation(&self) -> u64 {
        self.source_generation
    }
}

#[derive(Deserialize, Serialize)]
pub(super) struct Record {
    receipt: MoveReceipt,
    #[serde(skip)]
    pub(super) committed: bool,
    #[serde(skip)]
    abort_started: bool,
    #[serde(skip)]
    receipt_bytes: usize,
    #[serde(skip)]
    partial_confirmation: bool,
    #[serde(skip)]
    shared_terminal_prefix: bool,
    #[serde(skip)]
    digest: String,
    #[serde(skip)]
    receipt_start: usize,
    #[serde(skip)]
    torn_successor: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MoveDisposition {
    Prepared,
    Installed,
    Cancelling,
    Acknowledging,
}

pub struct MoveSettlement {
    pub session: StoredSession,
    pub index_updated: bool,
}

impl Store {
    fn journal_dir(&self) -> Option<PathBuf> {
        self.root.as_ref().map(|root| root.join(JOURNAL))
    }

    pub(super) fn read_move(&self, id: &str) -> Result<Option<Record>> {
        let Some(dir) = self.journal_dir() else {
            return Ok(None);
        };
        let result = (|| -> Result<Option<Record>> {
            if disk::directory(&dir)?.is_none() {
                return Ok(None);
            }
            let Some(record) = load_record(&dir.join(id), id)? else {
                return Ok(None);
            };
            if record.torn_successor && !self.current_move_path(&record.receipt)?.2 {
                return Err(append::fenced(
                    "torn move preparation has no verified predecessor",
                ));
            }
            Ok(Some(record))
        })();
        result.map_err(write_uncertain)
    }

    pub(super) fn has_explicit_move(&self, id: &str) -> Result<bool> {
        Ok(self
            .read_move(id)?
            .is_some_and(|record| !record.receipt.legacy))
    }

    fn write_move(
        &self,
        record: &Record,
        state: &mut State,
        previous: Option<(usize, bool)>,
    ) -> Result<()> {
        let dir = self.journal_dir().expect("file move journal");
        let payload = serde_json::to_vec(record)
            .map_err(|_| disk::invalid("could not encode move receipt"))?;
        let digest = checksum(&payload);
        let header = format!("{FORMAT}{digest}\n");
        let final_suffix = confirmation(&digest).len();
        let size = payload.len() + header.len();
        let path = dir.join(&record.receipt.id);
        if let Some((end, torn)) = previous
            .filter(|(end, _)| end + FRAME_HEADER + size + final_suffix <= JOURNAL_CHECKPOINT)
        {
            // The previous confirmation already persisted this directory entry.
            let mut file = disk::append_at(&path, false)
                .map_err(write_uncertain)?
                .ok_or_else(|| append::fenced("move journal disappeared before preparation"))?;
            let length = file
                .metadata()
                .map_err(disk::io)
                .map_err(write_uncertain)?
                .len();
            if length < end as u64 || (!torn && length != end as u64) {
                return Err(append::fenced("move journal changed before preparation"));
            }
            state.move_read_checked = false;
            if torn {
                file.set_len(end as u64)
                    .map_err(disk::io)
                    .map_err(write_uncertain)?;
            }
            let size = size as u32;
            let mut frame = format!("next:{size:08x}:{:08x}\n", !size).into_bytes();
            frame.extend_from_slice(header.as_bytes());
            frame.extend_from_slice(&payload);
            file.write_all(&frame)
                .map_err(disk::io)
                .map_err(write_uncertain)?;
            self.mark_move_pending(state);
            sync_file(&file)?;
        } else {
            let mut bytes = header.into_bytes();
            bytes.extend_from_slice(&payload);
            disk::atomic(&path, &bytes)?;
            self.mark_move_pending(state);
            disk::sync_directory(&dir).map_err(write_uncertain)?;
        }
        state.prepared_move = Some(record.receipt.operation);
        Ok(())
    }

    fn mark_move_pending(&self, state: &mut State) {
        state.move_sync = true;
        state.move_read_checked = true;
        self.moves.revision.fetch_add(1, Ordering::SeqCst);
    }

    pub(in crate::storage) fn check_move_write(&self, state: &State, id: &str) -> Result<()> {
        if state.move_sync {
            return Err(append::fenced("archive move requires settlement"));
        }
        if let Some(record) = self.read_move(id)? {
            if !record.committed {
                return Err(append::fenced("archive move requires settlement"));
            }
            self.current_move_path(&record.receipt)?;
        }
        Ok(())
    }

    pub(in crate::storage) fn check_move_read(&self, state: &mut State, id: &str) -> Result<bool> {
        if state.move_sync {
            return Ok(false);
        }
        if !state.move_read_checked {
            if let Some(record) = self.read_move(id)? {
                if !record.committed {
                    return Ok(false);
                }
                self.current_move_path(&record.receipt)?;
            }
            state.move_read_checked = true;
        }
        Ok(true)
    }

    pub(super) fn move_catalog_visible(&self, state: &State, id: &str) -> Result<bool> {
        if state.move_sync {
            return Ok(false);
        }
        if let Some(record) = self.read_move(id)? {
            if !record.committed {
                return Ok(false);
            }
            self.current_move_path(&record.receipt)?;
        }
        Ok(true)
    }

    pub async fn pending_move(
        &self,
        id: &str,
        cancel: &CancellationToken,
    ) -> Result<Option<MoveReceipt>> {
        if !disk::valid_id(id) {
            return Err(disk::invalid("invalid move session id"));
        }
        let owner = self.clone();
        let name = id.to_owned();
        self.at(id, cancel, move |state| {
            Ok(owner
                .read_move(&name)?
                .map(|record| record.receipt)
                .or_else(|| state.aborting_move.clone())
                .or_else(|| state.acknowledging_move.clone()))
        })
        .await
    }

    pub async fn pending_move_ids(
        &self,
        cancel: &CancellationToken,
    ) -> Result<ResultStream<String>> {
        let Some(journal) = self.journal_dir() else {
            return Ok(Box::pin(futures_util::stream::empty()));
        };
        let mut pending = super::lock(&self.moves.acknowledgments)?.clone();
        let mut records = scan::valid_names(self.jobs.clone(), journal, cancel.clone()).await?;
        Ok(Box::pin(async_stream::stream! {
            while let Some(result) = records.next().await {
                if let Ok(id) = &result {
                    pending.remove(id);
                }
                yield result;
            }
            for id in pending {
                yield Ok(id);
            }
        }))
    }

    pub async fn pending_moves(
        &self,
        cancel: CancellationToken,
    ) -> Result<ResultStream<MoveReceipt>> {
        let owner = self.clone();
        let mut names = self.pending_move_ids(&cancel).await?;
        Ok(Box::pin(async_stream::stream! {
            while let Some(name) = names.next().await {
                let result = match name {
                    Ok(name) => owner.pending_move(&name, &cancel).await,
                    Err(error) => Err(error),
                };
                match result { Ok(Some(receipt)) => yield Ok(receipt), Ok(None) => {}, Err(error) => yield Err(error) }
                if cancel.is_cancelled() || owner.jobs.stop.is_cancelled() { break; }
            }
        }))
    }

    async fn at_move<T: Send + 'static>(
        &self,
        id: &str,
        cancel: &CancellationToken,
        operation: impl FnOnce(&mut State) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let catalog = self.moves.catalog_cut.clone();
        let guard = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(super::cancelled()),
            _ = self.jobs.stop.cancelled() => return Err(super::cancelled()),
            guard = catalog.read_owned() => guard,
        };
        self.at(id, cancel, move |state| {
            let _guard = guard;
            operation(state)
        })
        .await
    }

    pub async fn begin_move(
        &self,
        session: &StoredSession,
        direction: MoveDirection,
        cancel: &CancellationToken,
    ) -> Result<Option<MoveReceipt>> {
        self.begin_move_request(session, direction, None, false, cancel)
            .await
    }

    pub async fn begin_move_with_operation(
        &self,
        session: &StoredSession,
        direction: MoveDirection,
        operation: Uuid,
        automatic: bool,
        cancel: &CancellationToken,
    ) -> Result<Option<MoveReceipt>> {
        if operation.is_nil() {
            return Err(disk::invalid("move operation must not be nil"));
        }
        self.begin_move_request(session, direction, Some(operation), automatic, cancel)
            .await
    }

    async fn begin_move_request(
        &self,
        session: &StoredSession,
        direction: MoveDirection,
        operation: Option<Uuid>,
        automatic: bool,
        cancel: &CancellationToken,
    ) -> Result<Option<MoveReceipt>> {
        if session.area != direction.from() {
            return Err(disk::changed("move must start in its source area"));
        }
        self.cap(session)?;
        let owner = self.clone();
        let (id, generation, request) = (session.id.clone(), session.generation, cancel.clone());
        self.at_move(&session.id, cancel, move |state| {
            let receipt = owner.prepare_move(
                state,
                &id,
                direction,
                Some((
                    generation,
                    operation.unwrap_or_else(Uuid::new_v4),
                    automatic,
                )),
                &request,
            )?;
            if let (Some(expected), Some(existing)) = (operation, receipt.as_ref())
                && expected != existing.operation()
            {
                return Err(disk::changed(
                    "a different archive operation already owns the session",
                ));
            }
            Ok(receipt)
        })
        .await
    }

    fn prepare_move(
        &self,
        state: &mut State,
        id: &str,
        direction: MoveDirection,
        generation: Option<(u64, Uuid, bool)>,
        cancel: &CancellationToken,
    ) -> Result<Option<MoveReceipt>> {
        let Some(root) = &self.root else {
            return Err(disk::changed("memory sessions cannot be archived"));
        };
        let from = direction.from();
        if let Some(aborted) = state.aborting_move.clone() {
            if !aborted.legacy {
                return Err(append::fenced("archive cancellation awaits acknowledgment"));
            }
            self.finish_abort(&aborted, state, disk::sync_directory)?;
        }
        let mut predecessor = None;
        if let Some(record) = self.read_move(id)? {
            let receipt = record.receipt;
            if record.abort_started {
                if !receipt.legacy {
                    return Err(append::fenced("archive cancellation awaits acknowledgment"));
                }
                self.finish_abort(&receipt, state, disk::sync_directory)?;
                return Err(disk::changed(
                    "previous archive move was revoked; retry the request",
                ));
            }
            let same_direction = receipt.direction == direction;
            if same_direction && (!record.committed || state.move_sync) {
                if generation.is_none()
                    || generation
                        .is_some_and(|(generation, ..)| generation == receipt.source_generation)
                {
                    return Ok(Some(receipt));
                }
                return Err(disk::changed(
                    "move receipt belongs to an earlier source generation",
                ));
            }
            if !record.committed || state.move_sync || !receipt.legacy {
                return Err(append::fenced(
                    "an archive move awaits settlement or acknowledgment",
                ));
            }
            let (_, _, installed) = self.current_move_path(&receipt)?;
            if generation.is_none() && same_direction && installed {
                return Ok(Some(receipt));
            }
            if generation.is_none() && !same_direction && installed {
                predecessor = Some((
                    record.receipt_bytes + confirmation(&record.digest).len(),
                    record.torn_successor,
                ));
            }
        }
        let source = self
            .owned_dir(id, from)
            .map_err(|error| archive_move_error(id, from, error))?;
        let target_parent = self.area(direction.to()).expect("file store");
        let destination = (|| {
            if disk::directory(&target_parent)?.is_none() {
                return Ok(None);
            }
            disk::optional(fs::symlink_metadata(target_parent.join(id)))
        })()
        .map_err(|error| archive_move_error(id, from, error))?;
        if source.is_some() && destination.is_some() {
            return Err(double(id));
        }
        let Some((path, meta)) = source else {
            return if destination.is_some_and(|meta| meta.is_dir()) && generation.is_none() {
                Ok(None)
            } else {
                Err(missing())
            };
        };
        let identity = disk::physical_id(&meta);
        let origin = self.stamp(state, id, from, disk::entry_id(&meta));
        if generation.is_some_and(|(expected, ..)| origin.generation != expected) {
            return Err(disk::changed("stale move source generation"));
        }
        self.check_incomplete_publication(state, id, &path)?;
        let entry = match direction {
            MoveDirection::Archive => {
                append::check_writable(state, Some(&path))?;
                if state.confirmed.is_some() {
                    return Err(append::fenced("pending tail repair before archive"));
                }
                let metadata = super::metadata::read(&path)?.unwrap_or_default();
                if !content_on_disk(&path, Some(&metadata))? {
                    return Ok(None);
                }
                disk::mkdir(&target_parent).map_err(|error| archive_move_error(id, from, error))?;
                let title = if metadata
                    .get("session_name")
                    .and_then(serde_json::Value::as_str)
                    .is_none_or(str::is_empty)
                {
                    match archive_title(
                        scan::Snapshot::open(&path, None, from),
                        StorageArea::Archived,
                        id,
                    )? {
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
                let time = chrono::Local::now()
                    .format("%Y-%m-%dT%H:%M:%S%.6f")
                    .to_string();
                Some(archive_index::entry(&metadata, id, title, Some(time)))
            }
            MoveDirection::Restore => {
                archive::unpack(&path, &self.jobs.stop, cancel)
                    .map_err(|error| archive_move_error(id, from, error))?;
                None
            }
        };
        self.jobs.check(cancel)?;
        if !self.move_journal_ready.load(Ordering::Acquire) {
            disk::mkdir(&root.join(JOURNAL))?;
            disk::sync_directory(root)?;
            self.move_journal_ready.store(true, Ordering::Release);
        }
        let receipt = MoveReceipt {
            id: id.into(),
            operation: generation.map_or_else(Uuid::new_v4, |(_, operation, _)| operation),
            direction,
            source_generation: origin.generation,
            identity,
            legacy: generation.is_none(),
            had_publication: super::publication::has_outcome(&path)?,
            index: entry,
            automatic: generation.is_some_and(|(_, _, automatic)| automatic),
            restore_at: (direction == MoveDirection::Restore && generation.is_some()).then(|| {
                chrono::Local::now()
                    .format("%Y-%m-%dT%H:%M:%S%.6f")
                    .to_string()
            }),
        };
        self.write_move(
            &Record {
                receipt: receipt.clone(),
                committed: false,
                abort_started: false,
                receipt_bytes: 0,
                partial_confirmation: false,
                shared_terminal_prefix: false,
                digest: String::new(),
                receipt_start: 0,
                torn_successor: false,
            },
            state,
            predecessor,
        )?;
        Ok(Some(receipt))
    }

    fn current_move_path(&self, receipt: &MoveReceipt) -> Result<(PathBuf, fs::Metadata, bool)> {
        let mut located = None;
        for area in [receipt.direction.from(), receipt.direction.to()] {
            let parent = self.area(area).expect("file move");
            if disk::directory(&parent).map_err(write_uncertain)?.is_none() {
                continue;
            }
            let path = parent.join(&receipt.id);
            if let Some(info) = disk::optional(fs::symlink_metadata(&path))? {
                if located.is_some() {
                    return Err(double(&receipt.id));
                }
                located = Some((path, info, area == receipt.direction.to()));
            }
        }
        let (path, info, placed) =
            located.ok_or_else(|| append::fenced("archive move directory is missing"))?;
        if !info.is_dir() || disk::physical_id(&info) != receipt.identity {
            return Err(append::fenced("archive move directory has been replaced"));
        }
        Ok((path, info, placed))
    }

    fn require_move(&self, receipt: &MoveReceipt) -> Result<Record> {
        self.read_move(&receipt.id)?
            .filter(|record| record.receipt == *receipt)
            .ok_or_else(|| disk::changed("move receipt is stale or already acknowledged"))
    }

    pub async fn move_disposition(
        &self,
        receipt: &MoveReceipt,
        cancel: &CancellationToken,
    ) -> Result<MoveDisposition> {
        let owner = self.clone();
        let ticket = receipt.clone();
        self.at(&receipt.id, cancel, move |state| {
            let installed = owner.current_move_path(&ticket)?.2;
            if installed && state.acknowledging_move.as_ref() == Some(&ticket) {
                return Ok(MoveDisposition::Acknowledging);
            }
            if !installed && state.aborting_move.as_ref() == Some(&ticket) {
                return Ok(MoveDisposition::Cancelling);
            }
            let record = owner.require_move(&ticket)?;
            match (installed, record.abort_started, record.committed) {
                (false, true, false) => Ok(MoveDisposition::Cancelling),
                (false, false, false)
                    if !record.partial_confirmation || record.shared_terminal_prefix =>
                {
                    Ok(MoveDisposition::Prepared)
                }
                (true, false, _) => Ok(MoveDisposition::Installed),
                _ => Err(append::fenced(
                    "archive receipt contradicts the physical location",
                )),
            }
        })
        .await
    }

    pub async fn retain_move_cancellation(
        &self,
        receipt: &MoveReceipt,
        cancel: &CancellationToken,
    ) -> Result<()> {
        let owner = self.clone();
        let ticket = receipt.clone();
        self.at_move(&receipt.id, cancel, move |state| {
            if state.aborting_move.as_ref() != Some(&ticket) {
                owner.require_move(&ticket)?;
            }
            owner.abort_move(&ticket, state, disk::sync_directory, true)
        })
        .await
    }

    pub async fn acknowledge_move_cancellation(
        &self,
        receipt: &MoveReceipt,
        cancel: &CancellationToken,
    ) -> Result<()> {
        let owner = self.clone();
        let ticket = receipt.clone();
        self.at_move(&receipt.id, cancel, move |state| {
            if state.aborting_move.as_ref() != Some(&ticket)
                && !owner.require_move(&ticket)?.abort_started
            {
                return Err(append::fenced("archive cancellation has no durable proof"));
            }
            owner.finish_abort(&ticket, state, disk::sync_directory)
        })
        .await
    }

    pub async fn cancel_move(
        &self,
        receipt: &MoveReceipt,
        cancel: &CancellationToken,
    ) -> Result<()> {
        if !disk::valid_id(&receipt.id) {
            return Err(disk::invalid("invalid move session id"));
        }
        let owner = self.clone();
        let ticket = receipt.clone();
        self.at_move(&receipt.id, cancel, move |state| {
            owner.finish_abort(&ticket, state, disk::sync_directory)
        })
        .await
    }

    fn finish_abort(
        &self,
        receipt: &MoveReceipt,
        state: &mut State,
        sync: impl Fn(&Path) -> Result<()>,
    ) -> Result<()> {
        self.abort_move(receipt, state, sync, false)
    }

    fn abort_move(
        &self,
        receipt: &MoveReceipt,
        state: &mut State,
        sync: impl Fn(&Path) -> Result<()>,
        retain: bool,
    ) -> Result<()> {
        let directory = self.journal_dir().expect("file move journal");
        let journal = directory.join(&receipt.id);
        if self.current_move_path(receipt)?.2 {
            return Err(append::fenced(
                "an installed archive move cannot be revoked",
            ));
        }
        if let Some(record) = self.read_move(&receipt.id)? {
            if record.receipt != *receipt || record.committed {
                return Err(disk::changed(
                    "archive move cannot be revoked with this ticket",
                ));
            }
            state.move_sync = true;
            state.aborting_move = Some(receipt.clone());
            let Some(mut file) = disk::append_at(&journal, false).map_err(write_uncertain)? else {
                return Err(append::fenced("move journal disappeared during revocation"));
            };
            let written = file
                .metadata()
                .map_err(disk::io)
                .map_err(write_uncertain)?
                .len()
                .checked_sub(record.receipt_bytes as u64)
                .ok_or_else(|| append::fenced("move revoke record shortened"))?
                as usize;
            if written > 1 && !record.abort_started {
                return Err(append::fenced(
                    "a confirming archive move cannot be revoked",
                ));
            }
            let aborted = abortion(&record.digest);
            file.write_all(&aborted.as_bytes()[written..])
                .map_err(disk::io)
                .map_err(write_uncertain)?;
            sync_file(&file)?;
            if retain {
                return sync(&directory).map_err(write_uncertain);
            }
            fs::remove_file(&journal)
                .map_err(disk::io)
                .map_err(write_uncertain)?;
        } else if retain && state.aborting_move.as_ref() == Some(receipt) {
            return sync(&directory).map_err(write_uncertain);
        } else if state
            .aborting_move
            .as_ref()
            .is_some_and(|active| active != receipt)
        {
            return Err(disk::changed(
                "archive move revocation belongs to another ticket",
            ));
        }
        if disk::directory(&directory)?.is_some() {
            sync(&directory).map_err(write_uncertain)?;
        }
        state.aborting_move = None;
        state.move_sync = false;
        state.prepared_move = None;
        state.move_read_checked = false;
        self.moves.revision.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    fn settle_disk(
        &self,
        receipt: &MoveReceipt,
        state: &mut State,
        cancel: &CancellationToken,
    ) -> Result<StoredSession> {
        self.settle_disk_with(receipt, state, cancel, disk::sync_directory)
    }

    fn settle_disk_with(
        &self,
        receipt: &MoveReceipt,
        state: &mut State,
        cancel: &CancellationToken,
        sync: impl Fn(&Path) -> Result<()>,
    ) -> Result<StoredSession> {
        self.settle_disk_and_archive_parent(receipt, state, cancel, &sync, &sync)
    }

    fn settle_disk_and_archive_parent(
        &self,
        receipt: &MoveReceipt,
        state: &mut State,
        cancel: &CancellationToken,
        sync: impl Fn(&Path) -> Result<()>,
        sync_archive: impl FnOnce(&Path) -> Result<()>,
    ) -> Result<StoredSession> {
        if state.aborting_move.as_ref() == Some(receipt) {
            self.abort_move(receipt, state, &sync, !receipt.legacy)?;
            return Err(disk::changed("archive move was revoked"));
        }
        let record = self.require_move(receipt)?;
        if record.abort_started {
            self.abort_move(receipt, state, &sync, !receipt.legacy)?;
            return Err(disk::changed("archive move was revoked"));
        }
        let (path, _, installed) = self.current_move_path(receipt)?;
        if record.committed && !installed {
            return Err(disk::changed(
                "confirmed move no longer owns its destination",
            ));
        }
        let root = self.root.as_ref().expect("file move");
        let destination = self
            .area(receipt.direction.to())
            .expect("file move")
            .join(&receipt.id);
        if !installed {
            // The journal may only have reached the page cache on an earlier failed prepare.
            if state.prepared_move != Some(receipt.operation) {
                let journal = root.join(JOURNAL);
                if record.receipt_start != 0 {
                    let file = disk::regular(&journal.join(&receipt.id), false)
                        .map_err(write_uncertain)?
                        .ok_or_else(|| {
                            append::fenced("move journal disappeared during preparation")
                        })?;
                    sync_file(&file)?;
                }
                sync(&journal).map_err(write_uncertain)?;
                state.prepared_move = Some(receipt.operation);
            }
            if receipt.direction == MoveDirection::Restore
                && (self.namespace.memory_contains(&receipt.id)?
                    || self.namespace.reserved(&receipt.id)?)
            {
                return Err(disk::changed("live destination has a different owner"));
            }
            if let Err(error) = self.jobs.check(cancel) {
                self.abort_move(receipt, state, &sync, !receipt.legacy)?;
                return Err(error);
            }
            if let Err(error) = self.moves.rename_locked(&path, &destination) {
                if known_rename_failure(&error)
                    && self
                        .current_move_path(receipt)
                        .is_ok_and(|(_, _, installed)| !installed)
                {
                    self.abort_move(receipt, state, &sync, !receipt.legacy)?;
                    return Err(archive_move_error(
                        &receipt.id,
                        receipt.direction.from(),
                        error,
                    ));
                }
                return Err(write_uncertain(error));
            }
            state.entries = [None, None];
            state.lineage = None;
        }
        let confirming = !record.committed || state.move_sync;
        if confirming {
            state.move_sync = true;
            sync(root).map_err(write_uncertain)?;
            sync_archive(&disk::archive_root(root)).map_err(write_uncertain)?;
        }
        let (_, mut directory, placed) = self.current_move_path(receipt)?;
        if !placed {
            return Err(append::fenced(
                "archive move destination changed before confirmation",
            ));
        }
        if confirming {
            if receipt.had_publication {
                super::publication::invalidate_outcomes(&destination)?;
            }
            let journal = root.join(JOURNAL).join(&receipt.id);
            let mut file = disk::append_at(&journal, false)
                .map_err(write_uncertain)?
                .ok_or_else(|| append::fenced("move journal disappeared during confirmation"))?;
            if record.partial_confirmation {
                file.set_len(record.receipt_bytes as u64)
                    .map_err(disk::io)
                    .map_err(write_uncertain)?;
            }
            if !record.committed {
                file.write_all(confirmation(&record.digest).as_bytes())
                    .map_err(disk::io)
                    .map_err(write_uncertain)?;
            }
            sync_file(&file)?;
            state.move_sync = false;
            state.move_read_checked = true;
            state.prepared_move = None;
            self.moves.revision.fetch_add(1, Ordering::SeqCst);
            let (_, actual, installed) = self.current_move_path(receipt)?;
            if !installed {
                return Err(append::fenced(
                    "archive move destination changed before returning a receipt",
                ));
            }
            directory = actual;
        }
        Ok(self.stamp(
            state,
            &receipt.id,
            receipt.direction.to(),
            disk::entry_id(&directory),
        ))
    }

    pub async fn settle_move(
        &self,
        receipt: &MoveReceipt,
        cancel: &CancellationToken,
    ) -> Result<MoveSettlement> {
        if !disk::valid_id(&receipt.id) {
            return Err(disk::invalid("invalid move session id"));
        }
        let owner = self.clone();
        let (ticket, request) = (receipt.clone(), cancel.clone());
        let session = self
            .at_move(&receipt.id, cancel, move |state| {
                owner.settle_disk(&ticket, state, &request)
            })
            .await?;
        let index_updated = self.update_archive_index(receipt, cancel).await;
        Ok(MoveSettlement {
            session,
            index_updated,
        })
    }

    pub(super) fn move_archive_time(
        &self,
        id: &str,
        path: &Path,
    ) -> Result<Option<(String, bool)>> {
        let Some(record) = self.read_move(id)? else {
            return Ok(None);
        };
        if !record.committed || record.receipt.direction != MoveDirection::Archive {
            return Ok(None);
        }
        let Some(info) = disk::directory(path)? else {
            return Ok(None);
        };
        if disk::physical_id(&info) != record.receipt.identity {
            return Err(append::fenced("archived directory was replaced"));
        }
        Ok(record
            .receipt
            .index
            .and_then(|entry| entry.archived_at)
            .map(|time| (time, !record.receipt.legacy)))
    }

    pub(super) fn legacy_index_move_matches(&self, receipt: &MoveReceipt) -> Result<bool> {
        Ok(self.current_move_path(receipt)?.2)
    }

    pub(super) fn index_move_matches(&self, receipt: &MoveReceipt) -> Result<bool> {
        Ok(self.require_move(receipt)?.committed && self.current_move_path(receipt)?.2)
    }
    pub async fn acknowledge_move(
        &self,
        receipt: &MoveReceipt,
        cancel: &CancellationToken,
    ) -> Result<bool> {
        self.acknowledge_move_with_index_policy(receipt, true, cancel)
            .await
    }

    pub async fn acknowledge_move_with_index_policy(
        &self,
        receipt: &MoveReceipt,
        recover_archive_time: bool,
        cancel: &CancellationToken,
    ) -> Result<bool> {
        if !disk::valid_id(&receipt.id) {
            return Err(disk::invalid("invalid move session id"));
        }
        let owner = self.clone();
        let ticket = receipt.clone();
        self.at_move(&receipt.id, cancel, move |state| {
            let Some(record) = owner.read_move(&ticket.id)? else {
                let dir = owner.journal_dir().expect("file move journal");
                let outstanding = state.acknowledging_move.as_ref() == Some(&ticket);
                if outstanding && !owner.current_move_path(&ticket)?.2 {
                    return Err(append::fenced(
                        "archive destination changed before acknowledgment",
                    ));
                }
                if disk::directory(&dir)?.is_some() {
                    disk::sync_directory(&dir).map_err(write_uncertain)?;
                }
                if outstanding {
                    state.acknowledging_move = None;
                    super::lock(&owner.moves.acknowledgments)?.remove(&ticket.id);
                }
                return Ok(outstanding);
            };
            if record.receipt != ticket {
                return Err(disk::changed("archive move has been superseded"));
            }
            if !record.committed || state.move_sync || !owner.current_move_path(&ticket)?.2 {
                return Err(append::fenced("archive move has not been confirmed"));
            }
            if let Some(time) = ticket
                .index
                .as_ref()
                .and_then(|entry| entry.archived_at.as_deref())
            {
                let path = owner
                    .area(StorageArea::Archived)
                    .expect("file archive")
                    .join(&ticket.id);
                archive_index::put_stamp(&path, time, recover_archive_time)?;
            }
            if !owner.current_move_path(&ticket)?.2 {
                return Err(append::fenced(
                    "archive move destination changed before acknowledgment",
                ));
            }
            let dir = owner.journal_dir().expect("file move journal");
            state.acknowledging_move = Some(ticket.clone());
            super::lock(&owner.moves.acknowledgments)?.insert(ticket.id.clone());
            fs::remove_file(dir.join(&ticket.id)).map_err(disk::io)?;
            disk::sync_directory(&dir).map_err(write_uncertain)?;
            state.acknowledging_move = None;
            super::lock(&owner.moves.acknowledgments)?.remove(&ticket.id);
            Ok(true)
        })
        .await
    }

    pub(super) async fn move_by_id(
        &self,
        id: &str,
        direction: MoveDirection,
        cancel: &CancellationToken,
    ) -> Result<()> {
        let id = match self.canonical(id, cancel).await? {
            Some(id) => id,
            None if self.pending_move(id, cancel).await?.is_some() => id.to_owned(),
            None => return Err(missing()),
        };
        let owner = self.clone();
        let (name, request) = (id.clone(), cancel.clone());
        let moved = self
            .at_move(&id, cancel, move |state| {
                let Some(receipt) = owner.prepare_move(state, &name, direction, None, &request)?
                else {
                    return Ok(None);
                };
                if !receipt.legacy {
                    return Err(append::fenced("archive move needs its explicit receipt"));
                }
                let projected = Cell::new(false);
                owner.settle_disk_and_archive_parent(
                    &receipt,
                    state,
                    &request,
                    disk::sync_directory,
                    |path| {
                        projected.set(owner.sync_legacy_archive_parent(path, &receipt)?);
                        Ok(())
                    },
                )?;
                Ok((!projected.get()).then_some(receipt))
            })
            .await?;
        if let Some(receipt) = moved {
            self.update_archive_index(&receipt, cancel).await;
        }
        Ok(())
    }
}

pub(in crate::storage) fn check_cutback_moves(
    root: &Path,
) -> anyhow::Result<std::collections::HashMap<String, String>> {
    use anyhow::{Context, ensure};

    let journal = root.join(JOURNAL);
    let mut timestamps = std::collections::HashMap::new();
    if disk::directory(&journal)?.is_none() {
        return Ok(timestamps);
    }
    for entry in fs::read_dir(&journal)? {
        let entry = entry?;
        let name = entry.file_name();
        let id = name.to_str().context("invalid move journal name")?;
        ensure!(
            disk::valid_id(id) && entry.file_type()?.is_file(),
            "invalid move journal entry at {:?}",
            entry.path()
        );
        super::super::cutback::file(&entry.path())?.context("move receipt disappeared")?;
        let record = load_record(&entry.path(), id)?.context("move receipt disappeared")?;
        let receipt = &record.receipt;
        ensure!(
            record.committed && receipt.legacy && !record.torn_successor,
            "session move requires settlement or acknowledgment for {id:?}"
        );
        let archived = disk::archive_root(root);
        let (source, target) = if receipt.direction == MoveDirection::Archive {
            (root, archived.as_path())
        } else {
            (archived.as_path(), root)
        };
        let info =
            disk::directory(&target.join(id))?.context("confirmed move destination disappeared")?;
        ensure!(
            disk::physical_id(&info) == receipt.identity
                && !super::super::cutback::exists(&source.join(id))?,
            "confirmed move directory replaced for {id:?}"
        );
        if let Some(row) = &receipt.index {
            let timestamp = row
                .archived_at
                .as_ref()
                .context("confirmed move has no archive time")?;
            timestamps.insert(id.to_owned(), timestamp.clone());
        }
    }
    Ok(timestamps)
}

fn load_record(path: &Path, id: &str) -> Result<Option<Record>> {
    let Some(mut file) = disk::regular(path, false)? else {
        return Ok(None);
    };
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes).map_err(disk::io)?;
    decode_journal(&bytes, id).map(Some)
}

fn decode_journal(bytes: &[u8], id: &str) -> Result<Record> {
    let mut start = 0;
    let mut frame_end = None;
    let mut predecessor: Option<MoveReceipt> = None;
    loop {
        let (mut record, suffix) = decode_receipt(&bytes[start..], start, id)?;
        if frame_end.is_some_and(|expected| expected != record.receipt_bytes) {
            return Err(disk::invalid("invalid move preparation length"));
        }
        if let Some(previous) = &predecessor
            && (!previous.legacy
                || !record.receipt.legacy
                || previous.direction == record.receipt.direction
                || previous.identity != record.receipt.identity)
        {
            return Err(disk::invalid(
                "move journal successor does not own the same session",
            ));
        }
        let marker = confirmation(&record.digest);
        if let Some(next) = suffix.strip_prefix(marker.as_bytes()) {
            record.committed = true;
            if next.is_empty() {
                return Ok(record);
            }
            if !record.receipt.legacy {
                return Err(disk::invalid("an explicit receipt cannot have a successor"));
            }
            let Some(size) = successor_size(next)? else {
                record.torn_successor = true;
                return Ok(record);
            };
            if next.len() < FRAME_HEADER + size {
                record.torn_successor = true;
                return Ok(record);
            }
            start = record.receipt_bytes + marker.len() + FRAME_HEADER;
            frame_end = Some(start + size);
            predecessor = Some(record.receipt);
        } else {
            let revoked = abortion(&record.digest);
            if !marker.as_bytes().starts_with(suffix) && !revoked.as_bytes().starts_with(suffix) {
                return Err(disk::invalid("invalid archive move terminal record"));
            }
            record.abort_started = suffix.len() > 1 && revoked.as_bytes().starts_with(suffix);
            record.partial_confirmation = !suffix.is_empty();
            record.shared_terminal_prefix = suffix == b"\n";
            return Ok(record);
        }
    }
}

fn decode_receipt<'a>(bytes: &'a [u8], start: usize, id: &str) -> Result<(Record, &'a [u8])> {
    let header_end = bytes
        .iter()
        .position(|byte| *byte == b'\n')
        .ok_or_else(|| disk::invalid("archive move header is missing"))?;
    let header = std::str::from_utf8(&bytes[..header_end])
        .ok()
        .and_then(|header| header.strip_prefix(FORMAT))
        .ok_or_else(|| disk::invalid("invalid archive move version or checksum"))?;
    let body = &bytes[header_end + 1..];
    let boundary = body
        .iter()
        .position(|byte| *byte == b'\n')
        .unwrap_or(body.len());
    let (payload, suffix) = body.split_at(boundary);
    if checksum(payload) != header {
        return Err(disk::invalid("archive move receipt checksum differs"));
    }
    let mut record: Record =
        serde_json::from_slice(payload).map_err(|_| disk::invalid("invalid move journal"))?;
    if record.receipt.id != id
        || record.receipt.identity.is_empty()
        || record.receipt.operation.is_nil()
        || match &record.receipt.index {
            Some(entry) => entry.id != id || record.receipt.direction != MoveDirection::Archive,
            None => record.receipt.direction != MoveDirection::Restore,
        }
    {
        return Err(disk::invalid("move journal has inconsistent identity"));
    }
    record.receipt_start = start;
    record.receipt_bytes = start + header_end + 1 + boundary;
    record.digest = header.into();
    Ok((record, suffix))
}

fn successor_size(bytes: &[u8]) -> Result<Option<usize>> {
    let bad = || disk::invalid("invalid successor move frame");
    for (offset, byte) in bytes.iter().take(FRAME_HEADER).enumerate() {
        let valid = match offset {
            0..5 => *byte == NEXT[offset],
            13 => *byte == b':',
            22 => *byte == b'\n',
            _ => byte.is_ascii_hexdigit(),
        };
        if !valid {
            return Err(bad());
        }
    }
    if bytes.len() < FRAME_HEADER {
        return Ok(None);
    }
    let hex = |part| {
        std::str::from_utf8(part)
            .ok()
            .and_then(|hex| u32::from_str_radix(hex, 16).ok())
            .ok_or_else(bad)
    };
    let size = hex(&bytes[NEXT.len()..13])?;
    if hex(&bytes[14..22])? != !size || size == 0 {
        return Err(bad());
    }
    Ok(Some(size as usize))
}

fn known_rename_failure(error: &GatewayError) -> bool {
    error
        .source
        .as_ref()
        .and_then(|cause| cause.downcast_ref::<std::io::Error>())
        .and_then(std::io::Error::raw_os_error)
        .is_some_and(|code| {
            matches!(
                code,
                libc::EACCES
                    | libc::EPERM
                    | libc::EXDEV
                    | libc::ENOSPC
                    | libc::EROFS
                    | libc::EINVAL
            )
        })
}

fn sync_file(file: &fs::File) -> Result<()> {
    file.sync_data().map_err(disk::io).map_err(write_uncertain)
}

fn double(id: &str) -> GatewayError {
    disk::changed(&format!(
        "session '{id}' exists in both live and archive dirs"
    ))
}

#[cfg(test)]
mod tests;
