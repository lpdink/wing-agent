use std::{
    fs,
    path::Path,
    sync::{Arc, atomic::Ordering},
};

use tokio::sync::oneshot;

use crate::boundary::storage::{HistoryLog, SessionFiles, StorageArea, StoredSession};
use crate::boundary::{CancellationToken, Document, ErrorKind, GatewayError, Result};

use super::{Capability, Generation, Log, Memory, State, Store, archived, disk, lock, missing};
use crate::storage::executor::{cancelled, overloaded};

const STAGING: &str = ".fork-staging";

pub(super) struct Stage {
    pub generation: u64,
    pub directory: Option<tempfile::TempDir>,
}

pub struct ForkStage {
    cap: Capability,
    pub history: Arc<dyn HistoryLog>,
    pub files: Arc<dyn SessionFiles>,
    discard: oneshot::Sender<oneshot::Sender<Result<()>>>,
}

pub(in crate::storage) fn clean_startup(root: &Path) -> Result<()> {
    let archive = disk::archive_root(root);
    for path in [root.join(STAGING), archive.join(".compress")] {
        if disk::directory(&path)?.is_some() {
            fs::remove_dir_all(&path).map_err(disk::io)?;
            disk::sync_directory(path.parent().expect("staging directory parent"))?;
        }
    }
    Ok(())
}

impl Store {
    pub async fn begin_fork(&self, id: &str, cancel: &CancellationToken) -> Result<ForkStage> {
        if !disk::valid_id(id) {
            return Err(disk::invalid("invalid fork destination session id"));
        }
        let slot = self
            .forks
            .clone()
            .try_acquire_owned()
            .map_err(|_| overloaded())?;
        let store = self.clone();
        let id = id.to_owned();
        let request = cancel.clone();
        let (ready, staged) = oneshot::channel();
        let (discard, dropped) = oneshot::channel::<oneshot::Sender<Result<()>>>();
        self.jobs.register(cancel, |actors| {
            actors.spawn(async move {
                let _slot = slot;
                let result = store.stage_fork(&id, &request).await;
                let entry = match result {
                    Ok(cap) => cap,
                    Err(error) => {
                        let _ = ready.send(Err(error));
                        return;
                    }
                };
                let published_or_discarded = if ready.send(Ok(entry.clone())).is_err() {
                    None
                } else {
                    tokio::select! {
                        ack = dropped => ack.ok(),
                        _ = store.jobs.stop.cancelled() => None,
                        _ = request.cancelled() => None,
                    }
                };
                let cleaned = store.discard_stage(entry).await;
                if let Some(ack) = published_or_discarded {
                    let _ = ack.send(cleaned);
                } else if let Err(error) = cleaned {
                    tracing::error!(session_id = %id, %error, "fork staging cleanup failed");
                }
            })
        })?;
        let cap = staged.await.map_err(|_| cancelled())??;
        Ok(ForkStage {
            history: Arc::new(Log {
                cap: cap.clone(),
                sealed: Arc::default(),
            }),
            files: Arc::new(cap.clone()),
            cap,
            discard,
        })
    }

    async fn stage_fork(&self, id: &str, cancel: &CancellationToken) -> Result<Capability> {
        let store = self.clone();
        let name = id.to_owned();
        let generation = self
            .at(id, cancel, move |state| {
                check_free(&store, state, &name)?;
                let directory = match &store.root {
                    Some(root) => {
                        let staging = root.join(STAGING);
                        disk::mkdir(&staging)?;
                        Some(
                            tempfile::Builder::new()
                                .prefix("fork-")
                                .tempdir_in(staging)
                                .map_err(disk::io)?,
                        )
                    }
                    None => None,
                };
                let generation = store.sequence.fetch_add(1, Ordering::Relaxed);
                state.stage = Some(Stage {
                    generation,
                    directory,
                });
                Ok(generation)
            })
            .await?;
        Ok(Capability {
            store: self.clone(),
            id: id.into(),
            area: StorageArea::Live,
            generation,
            staging: true,
        })
    }

    async fn discard_stage(&self, cap: Capability) -> Result<()> {
        let lease = self.lane(&cap.id)?;
        tokio::task::spawn_blocking(move || {
            let mut state = lock(&lease.lane.data)?;
            if state
                .stage
                .as_ref()
                .is_none_or(|stage| stage.generation != cap.generation)
            {
                return Ok(());
            }
            let stage = state.stage.take().expect("same staged generation");
            state.memory = Memory::default();
            state.confirmed = None;
            lease
                .lane
                .retained
                .store(state.retained(), Ordering::Release);
            if let Some(directory) = stage.directory {
                directory.close().map_err(disk::io)?;
            }
            Ok(())
        })
        .await
        .map_err(|cause| GatewayError {
            kind: ErrorKind::Internal,
            detail: "fork cleanup worker failed".into(),
            source: Some(cause.into()),
        })?
    }
}

fn check_free(store: &Store, state: &State, id: &str) -> Result<()> {
    if store.owned_dir(id, StorageArea::Archived)?.is_some() {
        return Err(archived());
    }
    if state.stage.is_some()
        || state.entries.iter().any(Option::is_some)
        || store.owned_dir(id, StorageArea::Live)?.is_some()
    {
        return Err(disk::changed(
            "fork destination is already reserved or exists",
        ));
    }
    Ok(())
}

impl ForkStage {
    pub fn id(&self) -> &str {
        &self.cap.id
    }

    pub fn generation(&self) -> u64 {
        self.cap.generation
    }

    pub async fn save_metadata(&self, data: Document, cancel: &CancellationToken) -> Result<()> {
        super::save_metadata(&self.cap, data, cancel).await
    }

    pub async fn discard(self) -> Result<()> {
        let (send, done) = oneshot::channel();
        self.discard.send(send).map_err(|_| cancelled())?;
        done.await.map_err(|_| cancelled())?
    }

    pub async fn publish(self, cancel: &CancellationToken) -> Result<StoredSession> {
        let store = self.cap.store.clone();
        let id = self.cap.id.clone();
        let generation = self.cap.generation;
        let request = cancel.clone();
        let owner = store.clone();
        let published = store
            .at(&self.cap.id, cancel, move |state| {
                let stage = state
                    .stage
                    .as_ref()
                    .filter(|stage| stage.generation == generation)
                    .ok_or_else(missing)?;
                if state.confirmed.is_some() {
                    return Err(super::append::fenced("fork history requires settlement"));
                }
                if owner.owned_dir(&id, StorageArea::Archived)?.is_some() {
                    return Err(archived());
                }
                let (identity, directories) = if let Some(staged) = &stage.directory {
                    let path = staged.path();
                    if disk::regular(&path.join(disk::METADATA), false)?.is_none() {
                        return Err(disk::invalid("fork metadata is required before publish"));
                    }
                    let root = owner.root.as_ref().expect("file stage with file store");
                    let identity = disk::entry_id(&fs::symlink_metadata(path).map_err(disk::io)?);
                    if disk::directory(&path.join("media"))?.is_some() {
                        disk::sync_directory(&path.join("media"))?;
                    }
                    if disk::directory(&path.join("files"))?.is_some() {
                        disk::sync_directory(&path.join("files"))?;
                    }
                    disk::sync_directory(path)?;
                    {
                        let _namespace = lock(&owner.moves.gate)?;
                        if owner.owned_dir(&id, StorageArea::Archived)?.is_some() {
                            return Err(archived());
                        }
                        owner.jobs.check(&request)?;
                        owner.moves.rename_locked(path, &root.join(&id))?;
                    }
                    (identity, Some((root.clone(), root.join(STAGING))))
                } else {
                    if state.memory.metadata.is_none() {
                        return Err(disk::invalid("fork metadata is required before publish"));
                    }
                    owner.jobs.check(&request)?;
                    (String::new(), None)
                };
                if let Some(directory) = state.stage.take().and_then(|stage| stage.directory) {
                    let _ = directory.keep();
                }
                state.entries[0] = Some(Generation {
                    identity,
                    number: generation,
                });
                state.lineage = None;
                if let Some((root, staging)) = directories {
                    for directory in [root, staging] {
                        disk::sync_directory(&directory).map_err(|error| GatewayError {
                            kind: ErrorKind::WriteUncertain,
                            detail: "fork installed but directory sync failed".into(),
                            source: Some(error.into()),
                        })?;
                    }
                }
                Ok(StoredSession {
                    id,
                    area: StorageArea::Live,
                    generation,
                })
            })
            .await;
        match published {
            Ok(session) => Ok(session),
            Err(error) => {
                if let Err(cleanup) = self.discard().await
                    && cleanup.kind != ErrorKind::Cancelled
                {
                    tracing::error!(%cleanup, "failed to remove unpublished fork");
                }
                Err(error)
            }
        }
    }
}
