use std::{
    fs::{self, Metadata},
    future::Future,
    io::{self, Read},
    path::Path,
    sync::{Arc, Mutex},
    thread,
};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tempfile::NamedTempFile;
use tokio::sync::watch;

use crate::boundary::{
    CancellationToken, Document, Result,
    storage::{StorageArea, StoredSession, StoredSummary},
};

use super::{
    Capability, State, Store, append, content_on_disk, disk, lock, publication, scan,
    write_uncertain,
};

pub(in crate::storage) const INTENT: &str = ".wing-metadata-write.json";

#[derive(Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
struct Image {
    inode: String,
    digest: [u8; 32],
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Intent {
    version: u8,
    directory: String,
    old: Image,
    next: Image,
}

pub(super) type Slot = watch::Sender<Option<Arc<ReadCut>>>;

pub(super) struct ReadCut {
    session: StoredSession,
    old: Vec<u8>,
    image: Image,
    staged: Mutex<Option<Image>>,
    directory: String,
    history: [Option<String>; 2],
}

struct Published(Slot);

impl Drop for Published {
    fn drop(&mut self) {
        self.0.send_replace(None);
    }
}

fn stable_bytes(path: &Path) -> Result<Option<(Image, Vec<u8>)>> {
    let Some(mut file) = disk::regular(path, false)? else {
        return Ok(None);
    };
    let before = file.metadata().map_err(disk::io)?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes).map_err(disk::io)?;
    let after = fs::symlink_metadata(path).map_err(disk::io)?;
    if !after.is_file()
        || disk::file_key(&before) != disk::file_key(&after)
        || after.len() != bytes.len() as u64
    {
        return Err(disk::changed(
            "session metadata file changed during inspection",
        ));
    }
    Ok(Some((
        Image {
            inode: disk::physical_id(&before),
            digest: Sha256::digest(&bytes).into(),
        },
        bytes,
    )))
}

fn staged_image(version: &Metadata, bytes: &[u8]) -> Image {
    Image {
        inode: disk::physical_id(version),
        digest: Sha256::digest(bytes).into(),
    }
}

struct Staged {
    file: NamedTempFile,
    version: Metadata,
}

impl Staged {
    fn write(path: &Path, bytes: &[u8], visible: bool) -> Result<Self> {
        let file = disk::stage_unsynced(path, bytes, visible)?;
        let version = file.as_file().metadata().map_err(disk::io)?;
        Ok(Self { file, version })
    }

    fn verify(&mut self) -> Result<()> {
        let current = fs::symlink_metadata(self.file.path()).map_err(|error| {
            self.file.disable_cleanup(true);
            disk::io(error)
        })?;
        if current.is_file() && disk::file_key(&current) == disk::file_key(&self.version) {
            return Ok(());
        }
        if !current.is_file() || disk::physical_id(&current) != disk::physical_id(&self.version) {
            self.file.disable_cleanup(true);
        }
        Err(disk::changed(
            "staged metadata update file changed before publication",
        ))
    }
}

fn sync_pair(
    data: impl FnOnce() -> io::Result<()> + Send,
    proof: impl FnOnce() -> io::Result<()>,
) -> Result<()> {
    thread::scope(|scope| {
        let worker = thread::Builder::new()
            .name("wing-metadata-sync".into())
            .spawn_scoped(scope, data)
            .map_err(disk::io)?;
        let proof = proof().map_err(disk::io);
        let data = worker.join().expect("metadata sync worker panicked");
        data.map_err(disk::io).and(proof)
    })
}

fn directory(path: &Path) -> Result<String> {
    disk::directory(path)?
        .as_ref()
        .map(disk::physical_id)
        .ok_or_else(|| disk::changed("session directory disappeared during metadata update"))
}

fn current(path: &Path, intent: &Intent) -> Result<bool> {
    if directory(path)? != intent.directory {
        return Err(disk::changed(
            "session directory replaced during metadata update",
        ));
    }
    let (found, _) = stable_bytes(&path.join(disk::METADATA))?
        .ok_or_else(|| disk::changed("session metadata disappeared during update"))?;
    if found == intent.next {
        Ok(true)
    } else if found == intent.old {
        Ok(false)
    } else {
        Err(disk::changed(
            "session metadata does not match either update image",
        ))
    }
}

fn clear(path: &Path) -> Result<()> {
    fs::remove_file(path.join(INTENT)).map_err(disk::io)?;
    disk::sync_directory(path)
}

pub(super) fn settle(path: &Path) -> Result<()> {
    let recover = || -> Result<()> {
        let Some(mut file) = disk::regular(&path.join(INTENT), false)? else {
            return Ok(());
        };
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes).map_err(disk::io)?;
        let intent: Intent = serde_json::from_slice(&bytes)
            .map_err(|_| disk::invalid("invalid metadata update proof"))?;
        if intent.version != 1 || intent.old.inode == intent.next.inode {
            return Err(disk::invalid("invalid metadata update proof"));
        }
        let installed = current(path, &intent)?;
        disk::sync_directory(path)?;
        if current(path, &intent)? != installed {
            return Err(disk::changed("metadata update changed during recovery"));
        }
        clear(path)
    };
    recover().map_err(write_uncertain)
}

pub(super) fn read(path: &Path) -> Result<Option<Document>> {
    settle(path)?;
    disk::read_metadata(&path.join(disk::METADATA))
}

pub(super) fn save(
    cap: &Capability,
    state: &mut State,
    path: &Path,
    mut data: Document,
) -> Result<()> {
    settle(path)?;
    let target = path.join(disk::METADATA);
    let Some((old, old_bytes)) = stable_bytes(&target)? else {
        if data.is_empty() {
            return Ok(());
        }
        return publication::save_first(&cap.store, state, path, &cap.id, cap.generation, &data);
    };
    let previous = super::super::json::decode_metadata(&old_bytes, false)?;
    if previous.is_none() {
        tracing::warn!(?target, "invalid storage JSON object");
    }
    publication::preserve_creation(previous.as_ref(), &mut data);
    // The explicit move receipt already fences recovery and offline cutback through its ACK.
    if cap.store.has_explicit_move(&cap.id)? {
        disk::atomic_visible(&target, &disk::encode_metadata(&data)?)?;
        return disk::sync_directory(path).map_err(write_uncertain);
    }
    let bytes = disk::encode_metadata(&data)?;
    let physical = directory(path)?;
    let view = if previous.is_some() {
        publish_cut(cap, state, path, &physical, &old, old_bytes)?
    } else {
        None
    };
    let _published = view.as_ref().map(|_| Published(state.metadata_cut.clone()));
    let mut temporary = Staged::write(&target, &bytes, true)?;
    let intent = Intent {
        version: 1,
        directory: physical,
        old,
        next: staged_image(&temporary.version, &bytes),
    };
    let staged_proof = serde_json::to_vec(&intent)
        .map_err(|_| disk::invalid("cannot encode metadata update proof"))
        .and_then(|bytes| Staged::write(&path.join(INTENT), &bytes, false));
    let mut proof = match staged_proof {
        Ok(proof) => proof,
        Err(error) => {
            return temporary
                .file
                .as_file()
                .sync_all()
                .map_err(disk::io)
                .and_then(|()| require_old(path, &intent))
                .and(temporary.verify())
                .and(Err(error));
        }
    };
    let synced = sync_pair(
        || temporary.file.as_file().sync_all(),
        || proof.file.as_file().sync_all(),
    );
    if synced.is_err() {
        return synced.and(temporary.verify()).and(proof.verify());
    }
    if let Some(view) = view {
        *lock(&view.staged)? = Some(Image {
            inode: intent.next.inode.clone(),
            digest: intent.next.digest,
        });
    }
    install(path, &target, temporary, proof, &intent)
}

fn require_old(path: &Path, intent: &Intent) -> Result<()> {
    if current(path, intent)? {
        return Err(disk::changed(
            "metadata update was installed before its proof",
        ));
    }
    Ok(())
}

fn install(
    path: &Path,
    target: &Path,
    mut temporary: Staged,
    mut proof: Staged,
    intent: &Intent,
) -> Result<()> {
    // Either file sync can stall while an external writer changes the directory or old image.
    require_old(path, intent)
        .and(temporary.verify())
        .and(proof.verify())?;
    proof
        .file
        .persist_noclobber(path.join(INTENT))
        .map_err(|error| disk::io(error.error))?;
    disk::sync_directory(path).map_err(write_uncertain)?;
    if current(path, intent).map_err(write_uncertain)? {
        return Err(write_uncertain(disk::changed(
            "metadata update installed by another writer",
        )));
    }
    if let Err(error) = temporary.verify().and_then(|()| {
        temporary
            .file
            .persist(target)
            .map_err(|error| disk::io(error.error))
    }) {
        if current(path, intent).map_err(write_uncertain)? {
            return Err(write_uncertain(error));
        }
        clear(path).map_err(write_uncertain)?;
        return Err(error);
    }
    disk::sync_directory(path).map_err(write_uncertain)?;
    if !current(path, intent).map_err(write_uncertain)? {
        return Err(write_uncertain(disk::changed(
            "metadata update lost its installed image",
        )));
    }
    clear(path).map_err(write_uncertain)
}

fn history_keys(path: &Path) -> Result<[Option<String>; 2]> {
    let key = |name| -> Result<_> {
        Ok(disk::optional(fs::symlink_metadata(path.join(name)))?
            .as_ref()
            .map(disk::file_key))
    };
    Ok([key(disk::HISTORY)?, key(disk::GZIP)?])
}

fn publish_cut(
    cap: &Capability,
    state: &State,
    path: &Path,
    directory: &str,
    image: &Image,
    old: Vec<u8>,
) -> Result<Option<Arc<ReadCut>>> {
    if state.confirmed.is_some() || state.intent.is_some() {
        return Ok(None);
    }
    let evidence = (|| -> Result<_> {
        if append::initial_hidden(path)?
            || disk::optional(fs::symlink_metadata(path.join(append::INTENT)))?.is_some()
        {
            return Ok(None);
        }
        history_keys(path).map(Some)
    })();
    let history = match evidence {
        Ok(Some(history)) => history,
        Ok(None) => return Ok(None),
        Err(error) => {
            tracing::debug!(session_id = cap.id, %error, "metadata update cannot share a verified history cut");
            return Ok(None);
        }
    };
    let cut = Arc::new(ReadCut {
        session: StoredSession {
            id: cap.id.clone(),
            generation: cap.generation,
            area: cap.area,
        },
        directory: directory.into(),
        image: Image {
            inode: image.inode.clone(),
            digest: image.digest,
        },
        staged: Mutex::default(),
        history,
        old,
    });
    state.metadata_cut.send_replace(Some(cut.clone()));
    Ok(Some(cut))
}

#[derive(Clone, Copy)]
pub(super) enum View {
    Summary,
    Creation,
}

pub(super) struct Query<'a> {
    pub id: &'a str,
    pub area: StorageArea,
    pub generation: Option<u64>,
    pub view: View,
    pub cancel: &'a CancellationToken,
}

impl Store {
    pub(super) async fn with_metadata_cut<T>(
        &self,
        query: Query<'_>,
        normal: impl Future<Output = Result<Option<T>>>,
        convert: impl FnOnce(StoredSummary) -> T,
    ) -> Result<Option<T>> {
        let Query {
            id,
            area,
            generation,
            view,
            cancel,
        } = query;
        self.jobs.check(cancel)?;
        if self.root.is_none() || area != StorageArea::Live {
            return normal.await;
        }
        let lease = self.lane(id)?;
        let slot = &lease.lane.metadata_cut;
        let mut changes = slot.subscribe();
        let mut normal = std::pin::pin!(normal);
        loop {
            let active = changes.borrow_and_update().clone();
            let cut = match active {
                Some(cut) => cut,
                None => tokio::select! {
                    biased;
                    result = &mut normal => return result,
                    ready = changes.wait_for(Option::is_some) => {
                        ready.expect("the lane owns its sender").clone().expect("a cut is present")
                    }
                },
            };
            let slot = slot.clone();
            let request = cancel.clone();
            let store = self.clone();
            let snapshot = self
                .jobs
                .run(cancel, move || {
                    let result = cut.project(&store, generation, view, &request);
                    if slot
                        .borrow()
                        .as_ref()
                        .is_some_and(|active| Arc::ptr_eq(active, &cut))
                    {
                        result.map(Some)
                    } else {
                        Ok(None)
                    }
                })
                .await?;
            if let Some(summary) = snapshot {
                return Ok(summary.map(convert));
            }
        }
    }
}

impl ReadCut {
    fn verify(&self, store: &Store, path: &Path) -> Result<()> {
        if directory(path)? != self.directory
            || history_keys(path)? != self.history
            || disk::optional(fs::symlink_metadata(path.join(append::INTENT)))?.is_some()
        {
            return Err(disk::changed("session changed during metadata projection"));
        }
        if publication::incomplete(&State::default(), path, &self.session.id)? {
            return Err(disk::changed(
                "publication changed during metadata projection",
            ));
        }
        store.check_move_write(&State::default(), &self.session.id)?;
        let (current, _) = stable_bytes(&path.join(disk::METADATA))?
            .ok_or_else(|| disk::changed("session metadata disappeared during projection"))?;
        if current != self.image && lock(&self.staged)?.as_ref() != Some(&current) {
            return Err(disk::changed("session metadata changed during projection"));
        }
        Ok(())
    }

    fn project(
        &self,
        store: &Store,
        generation: Option<u64>,
        view: View,
        cancel: &CancellationToken,
    ) -> Result<Option<StoredSummary>> {
        let (path, _) = store
            .owned_dir(&self.session.id, self.session.area)?
            .ok_or_else(|| disk::changed("session directory disappeared during projection"))?;
        super::archive_index::check_generation(generation, &self.session)?;
        self.verify(store, &path)?;
        let metadata = super::super::json::decode_metadata(&self.old, false)?
            .expect("captured valid metadata");
        let mut first_user_message = None;
        if matches!(view, View::Summary) {
            if !content_on_disk(&path, Some(&metadata))? {
                self.verify(store, &path)?;
                return Ok(None);
            }
            if metadata
                .get("session_name")
                .and_then(serde_json::Value::as_str)
                .is_none_or(str::is_empty)
                && let Some(snapshot) = scan::Snapshot::open(&path, None, self.session.area)?
            {
                first_user_message = scan::snapshot_title(snapshot, cancel, &store.jobs.stop)?;
            }
        }
        self.verify(store, &path)?;
        store.jobs.check(cancel)?;
        Ok(Some(StoredSummary {
            session: StoredSession {
                id: self.session.id.clone(),
                area: self.session.area,
                generation: self.session.generation,
            },
            metadata,
            first_user_message,
        }))
    }
}

#[cfg(test)]
mod tests;
