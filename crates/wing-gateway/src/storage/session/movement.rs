use std::{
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

const JOURNAL: &str = ".wing-moves";
const MAX_RECEIPT: u64 = 1024 * 1024;
const FORMAT: &str = "wing-move-v1:";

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
    digest: String,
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
            let Some(file) = disk::regular(&dir.join(id), false)? else {
                return Ok(None);
            };
            let mut bytes = Vec::new();
            file.take(MAX_RECEIPT + 1)
                .read_to_end(&mut bytes)
                .map_err(disk::io)?;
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
            let confirmation = confirmation(header);
            let abortion = abortion(header);
            let mut record: Record = serde_json::from_slice(payload)
                .map_err(|_| disk::invalid("invalid move journal"))?;
            record.committed = suffix == confirmation.as_bytes();
            record.abort_started = suffix.len() > 1 && abortion.as_bytes().starts_with(suffix);
            record.receipt_bytes = header_end + 1 + boundary;
            record.partial_confirmation = !suffix.is_empty() && !record.committed;
            record.digest = header.into();
            if bytes.len() as u64 > MAX_RECEIPT
                || (!confirmation.as_bytes().starts_with(suffix)
                    && !abortion.as_bytes().starts_with(suffix))
                || record.receipt.id != id
                || record.receipt.identity.is_empty()
                || record.receipt.operation.is_nil()
                || match &record.receipt.index {
                    Some(entry) => {
                        entry.id != id || record.receipt.direction != MoveDirection::Archive
                    }
                    None => record.receipt.direction != MoveDirection::Restore,
                }
            {
                return Err(disk::invalid("move journal has inconsistent identity"));
            }
            Ok(Some(record))
        })();
        result.map_err(write_uncertain)
    }

    fn write_move(&self, record: &Record, state: &mut State) -> Result<()> {
        let dir = self.journal_dir().expect("file move journal");
        let payload = serde_json::to_vec(record)
            .map_err(|_| disk::invalid("could not encode move receipt"))?;
        let digest = checksum(&payload);
        let header = format!("{FORMAT}{digest}\n");
        if (payload.len() + header.len() + confirmation(&digest).len()) as u64 > MAX_RECEIPT {
            return Err(disk::invalid("move receipt exceeds storage budget"));
        }
        let mut bytes = header.into_bytes();
        bytes.extend_from_slice(&payload);
        disk::atomic(&dir.join(&record.receipt.id), &bytes)?;
        state.move_sync = true;
        state.move_read_checked = true;
        self.moves.revision.fetch_add(1, Ordering::SeqCst);
        disk::sync_directory(&dir).map_err(write_uncertain)?;
        state.prepared_move = Some(record.receipt.operation);
        Ok(())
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

    pub(super) fn check_move_read(&self, state: &mut State, id: &str) -> Result<bool> {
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
                .or_else(|| state.aborting_move.clone()))
        })
        .await
    }

    pub async fn pending_moves(
        &self,
        cancel: CancellationToken,
    ) -> Result<ResultStream<MoveReceipt>> {
        let Some(journal) = self.journal_dir() else {
            return Ok(Box::pin(futures_util::stream::empty()));
        };
        let owner = self.clone();
        let mut names = scan::valid_names(self.jobs.clone(), journal, cancel.clone()).await?;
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

    pub async fn begin_move(
        &self,
        session: &StoredSession,
        direction: MoveDirection,
        cancel: &CancellationToken,
    ) -> Result<Option<MoveReceipt>> {
        if session.area != direction.from() {
            return Err(disk::changed("move must start in its source area"));
        }
        self.cap(session)?;
        let owner = self.clone();
        let (id, generation, request) = (session.id.clone(), session.generation, cancel.clone());
        self.at(&session.id, cancel, move |state| {
            owner.prepare_move(state, &id, direction, Some(generation), &request)
        })
        .await
    }

    fn prepare_move(
        &self,
        state: &mut State,
        id: &str,
        direction: MoveDirection,
        generation: Option<u64>,
        cancel: &CancellationToken,
    ) -> Result<Option<MoveReceipt>> {
        let Some(root) = &self.root else {
            return Err(disk::changed("memory sessions cannot be archived"));
        };
        let from = direction.from();
        if let Some(aborted) = state.aborting_move.clone() {
            self.finish_abort(&aborted, state, disk::sync_directory)?;
        }
        if let Some(record) = self.read_move(id)? {
            let receipt = record.receipt;
            if record.abort_started {
                self.finish_abort(&receipt, state, disk::sync_directory)?;
                return Err(disk::changed(
                    "previous archive move was revoked; retry the request",
                ));
            }
            let same_direction = receipt.direction == direction;
            if same_direction && (!record.committed || state.move_sync) {
                if generation.is_none() || generation == Some(receipt.source_generation) {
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
        if generation.is_some_and(|expected| origin.generation != expected) {
            return Err(disk::changed("stale move source generation"));
        }
        self.check_incomplete_publication(state, id, &path)?;
        let entry = match direction {
            MoveDirection::Archive => {
                append::check_writable(state, Some(&path))?;
                if state.confirmed.is_some() {
                    return Err(append::fenced("pending tail repair before archive"));
                }
                let metadata = disk::json_object(&path.join(disk::METADATA))?.unwrap_or_default();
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
            operation: Uuid::new_v4(),
            direction,
            source_generation: origin.generation,
            identity,
            legacy: generation.is_none(),
            had_publication: super::publication::has_outcome(&path)?,
            index: entry,
        };
        self.write_move(
            &Record {
                receipt: receipt.clone(),
                committed: false,
                abort_started: false,
                receipt_bytes: 0,
                partial_confirmation: false,
                digest: String::new(),
            },
            state,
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
        self.at(&receipt.id, cancel, move |state| {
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
            fs::remove_file(&journal)
                .map_err(disk::io)
                .map_err(write_uncertain)?;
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
        if state.aborting_move.as_ref() == Some(receipt) {
            self.finish_abort(receipt, state, &sync)?;
            return Err(disk::changed("archive move was revoked"));
        }
        let record = self.require_move(receipt)?;
        if record.abort_started {
            self.finish_abort(receipt, state, &sync)?;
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
                sync(&root.join(JOURNAL)).map_err(write_uncertain)?;
                state.prepared_move = Some(receipt.operation);
            }
            if receipt.direction == MoveDirection::Restore
                && (self.namespace.memory_contains(&receipt.id)?
                    || self.namespace.reserved(&receipt.id)?)
            {
                return Err(disk::changed("live destination has a different owner"));
            }
            if let Err(error) = self.jobs.check(cancel) {
                self.finish_abort(receipt, state, &sync)?;
                return Err(error);
            }
            if let Err(error) = self.moves.rename_locked(&path, &destination) {
                if known_rename_failure(&error)
                    && self
                        .current_move_path(receipt)
                        .is_ok_and(|(_, _, installed)| !installed)
                {
                    self.finish_abort(receipt, state, &sync)?;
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
            for parent in [root.to_owned(), disk::archive_root(root)] {
                sync(&parent).map_err(write_uncertain)?;
            }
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
            .at(&receipt.id, cancel, move |state| {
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

    pub(super) fn index_move_matches(&self, receipt: &MoveReceipt) -> Result<bool> {
        Ok(self.require_move(receipt)?.committed && self.current_move_path(receipt)?.2)
    }
    pub async fn acknowledge_move(
        &self,
        receipt: &MoveReceipt,
        cancel: &CancellationToken,
    ) -> Result<bool> {
        if !disk::valid_id(&receipt.id) {
            return Err(disk::invalid("invalid move session id"));
        }
        let owner = self.clone();
        let ticket = receipt.clone();
        self.at(&receipt.id, cancel, move |state| {
            let Some(record) = owner.read_move(&ticket.id)? else {
                let dir = owner.journal_dir().expect("file move journal");
                if disk::directory(&dir)?.is_some() {
                    disk::sync_directory(&dir).map_err(write_uncertain)?;
                }
                return Ok(false);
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
                archive_index::put_stamp(&path, time)?;
            }
            if !owner.current_move_path(&ticket)?.2 {
                return Err(append::fenced(
                    "archive move destination changed before acknowledgment",
                ));
            }
            let dir = owner.journal_dir().expect("file move journal");
            fs::remove_file(dir.join(&ticket.id)).map_err(disk::io)?;
            disk::sync_directory(&dir).map_err(write_uncertain)?;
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
            .at(&id, cancel, move |state| {
                let Some(receipt) = owner.prepare_move(state, &name, direction, None, &request)?
                else {
                    return Ok(None);
                };
                if !receipt.legacy {
                    return Err(append::fenced("archive move needs its explicit receipt"));
                }
                owner.settle_disk(&receipt, state, &request)?;
                Ok(Some(receipt))
            })
            .await?;
        if let Some(receipt) = moved {
            self.update_archive_index(&receipt, cancel).await;
        }
        Ok(())
    }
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
