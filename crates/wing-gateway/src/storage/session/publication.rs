use std::{fs, io::Read, path::Path};

use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::boundary::storage::{StorageArea, StoredSession, StoredSummary};
use crate::boundary::{CancellationToken, Document, Result, ResultStream};

use super::{Generation, State, Store, append, disk, index, scan, write_uncertain};

const MARKER: &str = ".wing-publication.json";

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PublicationKind {
    Creation,
    Fork,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct PublicationReceipt {
    pub(super) id: String,
    pub(super) generation: u64,
    kind: PublicationKind,
    identity: String,
    metadata_digest: [u8; 32],
}

impl PublicationReceipt {
    pub fn id(&self) -> &str {
        &self.id
    }
    pub fn generation(&self) -> u64 {
        self.generation
    }
    pub fn kind(&self) -> PublicationKind {
        self.kind
    }

    pub(super) fn new(
        id: &str,
        generation: u64,
        kind: PublicationKind,
        path: &Path,
        metadata: &[u8],
    ) -> Result<Self> {
        let info = fs::symlink_metadata(path).map_err(disk::io)?;
        Ok(Self {
            id: id.to_owned(),
            generation,
            kind,
            identity: disk::physical_id(&info),
            metadata_digest: Sha256::digest(metadata).into(),
        })
    }

    pub(super) fn install(&self, path: &Path) -> Result<()> {
        let bytes =
            serde_json::to_vec(self).map_err(|_| disk::invalid("invalid storage publication"))?;
        disk::atomic(&path.join(MARKER), &bytes)
    }

    fn check_directory(&self, path: &Path) -> Result<fs::Metadata> {
        let info = fs::symlink_metadata(path).map_err(disk::io)?;
        if !info.is_dir() || disk::physical_id(&info) != self.identity {
            return Err(append::fenced(
                "unconfirmed publication directory has changed",
            ));
        }
        Ok(info)
    }
}

pub(super) fn read(path: &Path, id: &str) -> Result<Option<PublicationReceipt>> {
    let read = (|| {
        let Some(mut file) = disk::regular(&path.join(MARKER), false)? else {
            return Ok(None);
        };
        let mut bytes = Vec::new();
        file.by_ref()
            .take(4097)
            .read_to_end(&mut bytes)
            .map_err(disk::io)?;
        let receipt: PublicationReceipt = serde_json::from_slice(&bytes)
            .map_err(|_| disk::invalid("invalid storage publication receipt"))?;
        if receipt.id != id || bytes.len() > 4096 {
            return Err(disk::invalid("invalid storage publication identity"));
        }
        receipt.check_directory(path)?;
        Ok(Some(receipt))
    })();
    read.map_err(write_uncertain)
}

pub(in crate::storage) fn incomplete(state: &State, path: &Path, id: &str) -> Result<bool> {
    Ok(state.publication.is_some() || read(path, id)?.is_some())
}

pub(super) fn finish(
    store: &Store,
    state: &mut State,
    path: &Path,
    receipt: &PublicationReceipt,
) -> Result<StoredSession> {
    let directory = receipt.check_directory(path).map_err(write_uncertain)?;
    let metadata = disk::read_bytes(&path.join(disk::METADATA)).map_err(write_uncertain)?;
    if metadata
        .is_none_or(|bytes| <[u8; 32]>::from(Sha256::digest(bytes)) != receipt.metadata_digest)
    {
        return Err(append::fenced(
            "publication metadata does not match its receipt",
        ));
    }
    let root = store.root.as_ref().expect("file publication");
    if receipt.kind == PublicationKind::Fork {
        let staging = root.join(super::fork::STAGING);
        if disk::directory(&staging)?.is_some() {
            disk::sync_directory(&staging).map_err(write_uncertain)?;
        }
        disk::sync_directory(root).map_err(write_uncertain)?;
    }
    disk::sync_directory(path).map_err(write_uncertain)?;
    disk::optional(fs::remove_file(path.join(MARKER))).map_err(write_uncertain)?;
    disk::sync_directory(path).map_err(write_uncertain)?;
    state.publication = None;
    state.fork_sync = None;
    state.entries[index(StorageArea::Live)] = Some(Generation {
        identity: disk::entry_id(&directory),
        number: receipt.generation,
    });
    Ok(StoredSession {
        id: receipt.id.clone(),
        area: StorageArea::Live,
        generation: receipt.generation,
    })
}

pub(super) fn save_first(
    store: &Store,
    state: &mut State,
    path: &Path,
    id: &str,
    generation: u64,
    data: &Document,
) -> Result<()> {
    crate::storage::json::check_depth(data)?;
    let bytes = serde_json::to_vec(data)
        .map_err(|_| disk::invalid("could not encode creation metadata"))?;
    let receipt = PublicationReceipt::new(id, generation, PublicationKind::Creation, path, &bytes)?;
    receipt.install(path)?;
    state.publication = Some(receipt.clone());
    disk::sync_directory(path).map_err(write_uncertain)?;
    disk::atomic(&path.join(disk::METADATA), &bytes).map_err(write_uncertain)?;
    finish(store, state, path, &receipt)?;
    Ok(())
}

pub(super) fn preserve_creation(previous: Option<&Document>, data: &mut Document) {
    if let Some(initial) = previous
        .and_then(|value| value.get("creation"))
        .filter(|value| value.is_object())
    {
        data.insert("creation".into(), initial.clone());
    }
}

impl Store {
    pub(super) fn check_incomplete_publication(
        &self,
        state: &State,
        id: &str,
        path: &Path,
    ) -> Result<()> {
        if incomplete(state, path, id)? {
            return Err(append::fenced("session publication requires settlement"));
        }
        Ok(())
    }

    pub async fn pending_publication(
        &self,
        id: &str,
        cancel: &CancellationToken,
    ) -> Result<Option<PublicationReceipt>> {
        if !disk::valid_id(id) {
            return Err(disk::invalid("invalid publication session id"));
        }
        let owner = self.clone();
        let name = id.to_owned();
        self.at(id, cancel, move |state| {
            let Some((path, _)) = owner.owned_dir(&name, StorageArea::Live)? else {
                return Ok(None);
            };
            if let Some(receipt) = &state.publication {
                receipt.check_directory(&path)?;
                return Ok(Some(receipt.clone()));
            }
            read(&path, &name)
        })
        .await
    }

    pub async fn pending_publications(
        &self,
        cancel: CancellationToken,
    ) -> Result<ResultStream<PublicationReceipt>> {
        let root = self.root.clone().expect("file publications");
        let mut names = scan::directories(self.jobs.clone(), root, cancel.clone()).await?;
        let owner = self.clone();
        Ok(Box::pin(async_stream::stream! {
            while let Some(item) = names.next().await {
                match item {
                    Ok(id) => match owner.pending_publication(&id, &cancel).await {
                        Ok(Some(receipt)) => yield Ok(receipt),
                        Ok(None) => {},
                        Err(error) => yield Err(error),
                    },
                    Err(error) => yield Err(error),
                }
                if cancel.is_cancelled() || owner.jobs.stop.is_cancelled() { break; }
            }
        }))
    }

    pub async fn settle_publication(
        &self,
        receipt: &PublicationReceipt,
        cancel: &CancellationToken,
    ) -> Result<Option<StoredSession>> {
        if !disk::valid_id(&receipt.id) {
            return Err(disk::invalid("invalid publication session id"));
        }
        let owner = self.clone();
        let expected = receipt.clone();
        self.at(&receipt.id, cancel, move |state| {
            let Some((path, _)) = owner.owned_dir(&expected.id, StorageArea::Live)? else {
                return Ok(None);
            };
            let Some(actual) = read(&path, &expected.id)?.or_else(|| state.publication.clone())
            else {
                return Ok(None);
            };
            if actual != expected {
                return Err(disk::changed("publication receipt has been superseded"));
            }
            if expected.kind == PublicationKind::Creation
                && disk::regular(&path.join(disk::METADATA), false)?.is_none()
            {
                expected.check_directory(&path)?;
                disk::optional(fs::remove_file(path.join(MARKER))).map_err(write_uncertain)?;
                disk::sync_directory(&path).map_err(write_uncertain)?;
                state.publication = None;
                return Ok(None);
            }
            state.publication = Some(expected.clone());
            finish(&owner, state, &path, &expected).map(Some)
        })
        .await
    }

    pub async fn creations(
        &self,
        area: StorageArea,
        cancel: CancellationToken,
    ) -> Result<ResultStream<StoredSummary>> {
        let mut ids = if let Some(path) = self.area(area) {
            scan::directories(self.jobs.clone(), path, cancel.clone()).await?
        } else {
            self.jobs.check(&cancel)?;
            let ids = if area == StorageArea::Live {
                super::lock(&self.lanes)?
                    .keys()
                    .cloned()
                    .collect::<Vec<_>>()
            } else {
                Vec::new()
            };
            Box::pin(futures_util::stream::iter(ids.into_iter().map(Ok)))
        };
        let (mut archived_hints, revision) = if area == StorageArea::Archived && self.root.is_some()
        {
            let (entries, revision) = self.archive_snapshot(&cancel).await?;
            (
                entries
                    .into_iter()
                    .map(|entry| (entry.id.clone(), entry))
                    .collect(),
                revision,
            )
        } else {
            (std::collections::HashMap::new(), 0)
        };
        let store = self.clone();
        Ok(Box::pin(async_stream::stream! {
            while let Some(next) = ids.next().await {
                let id = match next { Ok(id) => id, Err(error) => { yield Err(error); continue; } };
                let owner = store.clone();
                let name = id.clone();
                let hint = archived_hints.remove(&id);
                let result = store.at(&id, &cancel, move |state| {
                    if state.stage.is_some() || !owner.move_catalog_visible(state, &name)? { return Ok(None); }
                    let hint = hint.filter(|_| owner.moves.unchanged(revision));
                    let (identity, metadata) = if let Some((path, info)) = owner.owned_dir(&name, area)? {
                        if incomplete(state, &path, &name)? { return Ok(None); }
                        let metadata = match disk::read_bytes(&path.join(disk::METADATA))? {
                            Some(bytes) => match crate::storage::json::decode(&bytes) {
                                Ok(Some(metadata)) => Some(metadata),
                                _ => {
                                    tracing::warn!(session_id = %name, "legacy creation has invalid metadata; using available disk evidence");
                                    hint.is_none().then(Document::new)
                                }
                            },
                            None => None,
                        };
                        if metadata.is_none() && hint.is_none()
                            && (append::confirmed_limit(state, &path)?.or(state.confirmed) == Some(0)
                                || (disk::regular(&path.join(disk::HISTORY), false)?.is_none()
                                    && disk::regular(&path.join(disk::GZIP), false)?.is_none()))
                        { return Ok(None); }
                        (disk::entry_id(&info), metadata)
                    } else if owner.root.is_none() && (state.memory.metadata.is_some() || !state.memory.log.is_empty()) {
                        (String::new(), state.memory.metadata.clone())
                    } else { return Ok(None); };
                    let session = owner.stamp(state, &name, area, identity);
                    let summary = match (metadata, hint) {
                        (None, Some(hint)) => hint.into_summary(session),
                        (metadata, _) => StoredSummary { session, metadata: metadata.unwrap_or_default(), first_user_message: None },
                    };
                    Ok(Some(summary))
                }).await;
                match result { Ok(Some(summary)) => yield Ok(summary), Ok(None) => {}, Err(error) => yield Err(error) }
                if cancel.is_cancelled() || store.jobs.stop.is_cancelled() { break; }
            }
        }))
    }
}

#[cfg(test)]
mod tests;
