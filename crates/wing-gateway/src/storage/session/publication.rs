use std::{fs, io::Read, path::Path};

use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::boundary::storage::{StorageArea, StoredSession, StoredSummary};
use crate::boundary::{CancellationToken, Document, Result, ResultStream};

use super::{Generation, State, Store, append, disk, index, scan, write_uncertain};

const MARKER: &str = ".wing-publication.json";
const SETTLED: &str = ".wing-publication-settled.json";
const ABORTED: &str = ".wing-publication-aborted.json";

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

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct PublicationEvidence {
    version: u8,
    digest: [u8; 32],
    receipt: Box<serde_json::value::RawValue>,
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
        let receipt = serde_json::value::to_raw_value(self)
            .map_err(|_| disk::invalid("invalid storage publication"))?;
        let evidence = PublicationEvidence {
            version: 1,
            digest: Sha256::digest(receipt.get()).into(),
            receipt,
        };
        let bytes = serde_json::to_vec(&evidence)
            .map_err(|_| disk::invalid("invalid storage publication"))?;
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
    read_receipt(path, id, MARKER)
}

fn read_receipt(path: &Path, id: &str, name: &str) -> Result<Option<PublicationReceipt>> {
    let read = (|| {
        let Some(mut file) = disk::regular(&path.join(name), false)? else {
            return Ok(None);
        };
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes).map_err(disk::io)?;
        let evidence: PublicationEvidence = serde_json::from_slice(&bytes)
            .map_err(|_| disk::invalid("invalid storage publication evidence"))?;
        if evidence.version != 1
            || <[u8; 32]>::from(Sha256::digest(evidence.receipt.get())) != evidence.digest
        {
            return Err(disk::invalid("storage publication integrity check failed"));
        }
        let receipt: PublicationReceipt = serde_json::from_str(evidence.receipt.get())
            .map_err(|_| disk::invalid("invalid storage publication receipt"))?;
        if receipt.id != id {
            return Err(disk::invalid("invalid storage publication identity"));
        }
        receipt.check_directory(path)?;
        Ok(Some(receipt))
    })();
    read.map_err(write_uncertain)
}

pub(in crate::storage) fn check_cutback_publication(path: &Path, id: &str) -> anyhow::Result<()> {
    anyhow::ensure!(
        read(path, id)?.is_none(),
        "session publication requires settlement"
    );
    let settled = read_receipt(path, id, SETTLED)?;
    let aborted = read_receipt(path, id, ABORTED)?;
    let metadata = disk::regular(&path.join(disk::METADATA), false)?.is_some();
    anyhow::ensure!(
        settled.is_none() || (metadata && aborted.is_none()),
        "publication outcome has conflicting or missing metadata"
    );
    if aborted.is_some() {
        anyhow::ensure!(
            !metadata
                && !super::super::cutback::exists(&path.join(disk::HISTORY))?
                && !super::super::cutback::exists(&path.join(disk::GZIP))?,
            "aborted publication has visible session data"
        );
    }
    Ok(())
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
    install_outcome(path, receipt, SETTLED)?;
    state.publication = None;
    state.fork_sync = None;
    store
        .history_visibility
        .fetch_add(1, super::Ordering::SeqCst);
    Ok(published(state, receipt, &directory))
}

pub(super) fn has_outcome(path: &Path) -> Result<bool> {
    Ok(disk::regular(&path.join(SETTLED), false)?.is_some()
        || disk::regular(&path.join(ABORTED), false)?.is_some())
}

pub(super) fn invalidate_outcomes(path: &Path) -> Result<()> {
    for name in [SETTLED, ABORTED] {
        disk::optional(fs::remove_file(path.join(name))).map_err(write_uncertain)?;
    }
    disk::sync_directory(path).map_err(write_uncertain)
}

fn install_outcome(path: &Path, receipt: &PublicationReceipt, name: &str) -> Result<()> {
    if read(path, &receipt.id)?.is_some() {
        fs::rename(path.join(MARKER), path.join(name))
            .map_err(disk::io)
            .map_err(write_uncertain)?;
    } else if read_receipt(path, &receipt.id, name)?.as_ref() != Some(receipt) {
        return Err(append::fenced(
            "publication outcome changed before confirmation",
        ));
    }
    disk::sync_directory(path).map_err(write_uncertain)
}

fn published(
    state: &mut State,
    receipt: &PublicationReceipt,
    directory: &fs::Metadata,
) -> StoredSession {
    let area = StorageArea::Live;
    let identity = disk::entry_id(directory);
    let slot = &mut state.entries[index(area)];
    if slot.as_ref().is_none_or(|entry| entry.identity != identity) {
        *slot = Some(Generation {
            identity,
            number: receipt.generation,
        });
    }
    let entry = slot.as_ref().expect("published directory generation");
    StoredSession {
        id: receipt.id.clone(),
        area,
        generation: entry.number,
    }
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
    disk::atomic_visible(&path.join(disk::METADATA), &bytes).map_err(write_uncertain)?;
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
        let Some(name) = self.canonical(id, cancel).await? else {
            return Ok(None);
        };
        let owner = self.clone();
        let scope = name.clone();
        self.at(&scope, cancel, move |state| {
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
            owner.check_move_write(state, &expected.id)?;
            let Some((path, _)) = owner.owned_dir(&expected.id, StorageArea::Live)? else {
                return Err(disk::changed("publication target no longer exists"));
            };
            let directory = expected.check_directory(&path).map_err(write_uncertain)?;
            let active = read(&path, &expected.id)?.or_else(|| state.publication.clone());
            if let Some(actual) = active {
                if actual != expected {
                    return Err(disk::changed("publication receipt has been superseded"));
                }
                state.publication = Some(expected.clone());
                if expected.kind == PublicationKind::Creation
                    && disk::regular(&path.join(disk::METADATA), false)?.is_none()
                {
                    install_outcome(&path, &expected, ABORTED)?;
                    state.publication = None;
                    return Ok(None);
                }
                return finish(&owner, state, &path, &expected).map(Some);
            }
            if let Some(done) = read_receipt(&path, &expected.id, SETTLED)? {
                if done != expected {
                    return Err(disk::changed("publication receipt has been superseded"));
                }
                disk::sync_directory(&path).map_err(write_uncertain)?;
                return Ok(Some(published(state, &expected, &directory)));
            }
            if read_receipt(&path, &expected.id, ABORTED)?.as_ref() == Some(&expected) {
                disk::sync_directory(&path).map_err(write_uncertain)?;
                return Ok(None);
            }
            Err(disk::changed("publication outcome is unavailable"))
        })
        .await
    }

    pub async fn creations(
        &self,
        area: StorageArea,
        cancel: CancellationToken,
    ) -> Result<ResultStream<StoredSummary>> {
        let scan_started = std::time::SystemTime::now();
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
        let hints = if area == StorageArea::Archived {
            if let Some(root) = self.area(area) {
                Some(
                    self.jobs
                        .run(&cancel, move || {
                            Ok(super::archive_index::creation_hints(&root)
                                .map_err(std::sync::Arc::new))
                        })
                        .await?,
                )
            } else {
                None
            }
        } else {
            None
        };
        let hints = std::sync::Arc::new(hints);
        let store = self.clone();
        Ok(Box::pin(async_stream::stream! {
            while let Some(next) = ids.next().await {
                let id = match next { Ok(id) => id, Err(error) => { yield Err(error); continue; } };
                let owner = store.clone();
                let name = id.clone();
                let hints = hints.clone();
                let ordinary = store.at(&id, &cancel, move |state| {
                    if state.stage.is_some() || !owner.move_catalog_visible(state, &name)? { return Ok(None); }
                    let mut hint = None;
                    let (identity, metadata) = if let Some((path, info)) = owner.owned_dir(&name, area)? {
                        if incomplete(state, &path, &name)? { return Ok(None); }
                        if append::initial_hidden(&path)? { return Ok(None); }
                        super::metadata::settle(&path)?;
                        let metadata = match disk::read_bytes(&path.join(disk::METADATA))? {
                            Some(bytes) => match crate::storage::json::decode(&bytes) {
                                Ok(Some(metadata)) => Some(metadata),
                                _ => {
                                    tracing::warn!(session_id = %name, "legacy creation has invalid metadata; using available disk evidence");
                                    (area == StorageArea::Live).then(Document::new)
                                }
                            },
                            None => None,
                        };
                        if metadata.is_none() {
                            if let Some(catalog) = hints.as_ref() {
                                let catalog = catalog.as_ref().map_err(|error| crate::boundary::GatewayError {
                                    kind: error.kind,
                                    detail: error.detail.clone(),
                                    source: Some(anyhow::Error::new(error.clone())),
                                })?;
                                hint = catalog.get(&name, &info, scan_started);
                            }
                            if hint.is_none() && (append::confirmed_limit(state, &path)?.or(state.confirmed) == Some(0)
                                || (disk::regular(&path.join(disk::HISTORY), false)?.is_none()
                                    && disk::regular(&path.join(disk::GZIP), false)?.is_none()))
                            { return Ok(None); }
                        }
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
                });
                let result = store.with_metadata_cut(
                    super::metadata::Query { id: &id, area, generation: None, view: super::metadata::View::Creation, cancel: &cancel },
                    ordinary,
                    std::convert::identity,
                ).await;
                match result { Ok(Some(summary)) => yield Ok(summary), Ok(None) => {}, Err(error) => yield Err(error) }
                if cancel.is_cancelled() || store.jobs.stop.is_cancelled() { break; }
            }
        }))
    }
}

#[cfg(test)]
mod tests;
