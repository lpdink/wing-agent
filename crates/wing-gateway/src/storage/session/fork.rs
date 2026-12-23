use std::{
    fs,
    path::Path,
    sync::{Arc, atomic::Ordering},
};

use tokio::sync::oneshot;

use crate::boundary::storage::{HistoryLog, SessionFiles, StorageArea, StoredSession};
use crate::boundary::{CancellationToken, Document, ErrorKind, GatewayError, Result};

use super::{
    Capability, Generation, Log, Memory, State, Store, archived, disk, lock, missing, publication,
};
use crate::storage::executor::{cancelled, overloaded};

pub(super) const STAGING: &str = ".fork-staging";

pub(super) struct Stage {
    pub generation: u64,
    pub directory: Option<tempfile::TempDir>,
}

#[derive(Clone)]
pub struct ForkPublishTicket {
    cap: Capability,
}

pub struct ForkStage {
    cap: Capability,
    lifetime: CancellationToken,
    pub history: Arc<dyn HistoryLog>,
    pub files: Arc<dyn SessionFiles>,
    discard: oneshot::Sender<oneshot::Sender<Result<()>>>,
}

pub(in crate::storage) fn clean_startup(root: &Path) {
    let archive = disk::archive_root(root);
    for path in [root.join(STAGING), archive.join(".compress")] {
        let clean = (|| -> Result<()> {
            let parent = path.parent().expect("staging directory parent");
            if disk::directory(parent)?.is_some() && disk::directory(&path)?.is_some() {
                fs::remove_dir_all(&path).map_err(disk::io)?;
                disk::sync_directory(path.parent().expect("staging directory parent"))?;
            }
            Ok(())
        })();
        if let Err(error) = clean {
            tracing::warn!(?path, %error, "could not clean private storage staging at startup");
        }
    }
    for directory in [archive, root.join(".wing-moves")] {
        if let Err(error) = disk::clean_atomic_temps(&directory) {
            tracing::warn!(?directory, %error, "could not clean interrupted storage writes");
        }
    }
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
            lifetime: cancel.clone(),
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
                if let Some(path) = store.namespace.reservation(&name) {
                    let parent = path.parent().expect("reservation parent");
                    disk::mkdir(parent.parent().expect("fork staging parent"))?;
                    disk::mkdir(parent)?;
                    fs::create_dir(path).map_err(|error| {
                        if error.kind() == std::io::ErrorKind::AlreadyExists {
                            disk::changed("session is reserved by a fork")
                        } else {
                            disk::io(error)
                        }
                    })?;
                }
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
        let order = lease.lane.order.clone().lock_owned().await;
        tokio::task::spawn_blocking(move || {
            let _order = order;
            let mut state = lock(&lease.lane.data)?;
            if state
                .stage
                .as_ref()
                .is_none_or(|stage| stage.generation != cap.generation)
            {
                return Ok(());
            }
            let stage = state.stage.take().expect("same staged generation");
            let release = release_reservation(&cap.store, &cap.id);
            state.memory = Memory::default();
            state.confirmed = None;
            lease
                .lane
                .retained
                .store(state.retained(), Ordering::Release);
            if let Some(directory) = stage.directory {
                directory.close().map_err(disk::io)?;
            }
            release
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
    store.check_move_write(state, id)?;
    if store.namespace.archive_exists(id)? {
        return Err(archived());
    }
    let on_disk = store
        .namespace
        .file_root
        .as_ref()
        .map(|root| disk::directory(&root.join(id)))
        .transpose()?
        .flatten()
        .is_some();
    if state.stage.is_some()
        || state.entries.iter().any(Option::is_some)
        || on_disk
        || store.namespace.memory_contains(id)?
        || store.namespace.reserved(id)?
    {
        return Err(disk::changed(
            "fork destination is already reserved or exists",
        ));
    }
    Ok(())
}

fn release_reservation(store: &Store, id: &str) -> Result<()> {
    if let Some(path) = store.namespace.reservation(id) {
        disk::optional(fs::remove_dir(path))?;
    }
    Ok(())
}

fn sync_publication(store: &Store, state: &mut State) -> Result<()> {
    if let Some(receipt) = state.publication.clone() {
        let root = store.root.as_ref().expect("file fork");
        publication::finish(store, state, &root.join(&receipt.id), &receipt)?;
    }
    state.fork_sync = None;
    Ok(())
}

impl ForkPublishTicket {
    pub async fn settle(&self, cancel: &CancellationToken) -> Result<Option<StoredSession>> {
        let cap = self.cap.clone();
        self.cap
            .store
            .at(&self.cap.id, cancel, move |state| {
                if state
                    .stage
                    .as_ref()
                    .is_some_and(|stage| stage.generation == cap.generation)
                {
                    return Err(super::append::fenced("fork has not published or discarded"));
                }
                if state.entries[0]
                    .as_ref()
                    .is_none_or(|entry| entry.number != cap.generation)
                {
                    return Ok(None);
                }
                if let Some((_, info)) = cap.store.owned_dir(&cap.id, StorageArea::Live)? {
                    if state.entries[0]
                        .as_ref()
                        .is_none_or(|entry| entry.identity != disk::entry_id(&info))
                    {
                        return Ok(None);
                    }
                } else if cap.store.root.is_some() {
                    return Ok(None);
                }
                if state.fork_sync == Some(cap.generation) {
                    sync_publication(&cap.store, state)?;
                }
                Ok(Some(StoredSession {
                    id: cap.id,
                    area: StorageArea::Live,
                    generation: cap.generation,
                }))
            })
            .await
    }
}

impl ForkStage {
    pub fn id(&self) -> &str {
        &self.cap.id
    }

    pub fn publish_ticket(&self) -> ForkPublishTicket {
        ForkPublishTicket {
            cap: self.cap.clone(),
        }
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
        self.publish_with(cancel, || Ok(()), sync_publication).await
    }

    async fn publish_with(
        self,
        cancel: &CancellationToken,
        before_install: impl FnOnce() -> Result<()> + Send + 'static,
        finish: impl FnOnce(&Store, &mut State) -> Result<()> + Send + 'static,
    ) -> Result<StoredSession> {
        let store = self.cap.store.clone();
        let id = self.cap.id.clone();
        let generation = self.cap.generation;
        let request = cancel.child_token();
        let _abandoned = request.clone().drop_guard();
        let owner = store.clone();
        let lifetime = self.lifetime.clone();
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
                if owner.namespace.archive_exists(&id)? {
                    return Err(archived());
                }
                before_install()?;
                let mut pending = None;
                let identity = if let Some(staged) = &stage.directory {
                    let path = staged.path();
                    let Some(metadata) = disk::read_bytes(&path.join(disk::METADATA))? else {
                        return Err(disk::invalid("fork metadata is required before publish"));
                    };
                    let receipt = publication::PublicationReceipt::new(&id, generation, publication::PublicationKind::Fork, path, &metadata)?;
                    receipt.install(path)?;
                    pending = Some(receipt);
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
                        if owner.namespace.archive_exists(&id)? {
                            return Err(archived());
                        }
                        owner.jobs.check(&lifetime)?;
                        owner.jobs.check(&request)?;
                        owner.moves.rename_locked(path, &root.join(&id))?;
                        if let Err(error) = release_reservation(&owner, &id) {
                            tracing::warn!(%error, session_id = %id, "could not release published fork reservation");
                        }
                    }
                    identity
                } else {
                    if state.memory.metadata.is_none() {
                        return Err(disk::invalid("fork metadata is required before publish"));
                    }
                    owner.jobs.check(&lifetime)?;
                    owner.jobs.check(&request)?;
                    if let Err(error) = release_reservation(&owner, &id) {
                        tracing::warn!(%error, session_id = %id, "could not release published fork reservation");
                    }
                    owner.namespace.claim_memory(&id)?;
                    String::new()
                };
                if let Some(directory) = state.stage.take().and_then(|stage| stage.directory) {
                    let _ = directory.keep();
                }
                state.entries[0] = Some(Generation {
                    identity,
                    number: generation,
                });
                state.lineage = None;
                if owner.root.is_some() {
                    state.fork_sync = Some(generation);
                    state.publication = pending;
                    finish(&owner, state)?;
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

#[cfg(test)]
mod tests;
