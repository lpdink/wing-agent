use std::{
    fs::{self, File},
    io::{self, Read, Write},
    path::{Path, PathBuf},
};

use flate2::{Compression, read::MultiGzDecoder, write::GzEncoder};
use futures_util::StreamExt;

use crate::boundary::storage::{ArchiveBudget, StorageArea};
use crate::boundary::{CancellationToken, Result};

use super::{
    disk::{self, GZIP, HISTORY},
    executor::cancelled,
    scan,
    session::Store,
};

const MIN_BYTES: u64 = 8192;
const CHUNK: usize = 64 * 1024;

fn remove(path: &Path) -> Result<()> {
    disk::optional(fs::remove_file(path)).map(|_| ())
}

const UNPACK_SYNC: &str = ".wing-unpack-sync";
const COMPRESS_SYNC: &str = ".wing-compress-sync";

pub(super) fn check_cutback_replacement(path: &Path) -> anyhow::Result<()> {
    for name in [UNPACK_SYNC, COMPRESS_SYNC] {
        anyhow::ensure!(
            !super::cutback::exists(&path.join(name))?,
            "archive replacement requires settlement: {name}"
        );
    }
    Ok(())
}

fn start_replacement(path: &Path, marker: &str) -> Result<()> {
    disk::atomic(&path.join(marker), b"1")?;
    disk::sync_directory(path)
}

fn finish_replacement(path: &Path, marker: &str) -> Result<()> {
    let marker = path.join(marker);
    if disk::regular(&marker, false)?.is_some() {
        disk::sync_directory(path)?;
        remove(&marker)?;
    }
    Ok(())
}

pub(super) fn unpack(
    directory: &Path,
    stop: &CancellationToken,
    cancel: &CancellationToken,
) -> Result<()> {
    let plain = directory.join(HISTORY);
    let zipped = directory.join(GZIP);
    for entry in fs::read_dir(directory).map_err(disk::io)? {
        let entry = entry.map_err(disk::io)?;
        if entry
            .file_name()
            .to_string_lossy()
            .starts_with("history.jsonl.tmp.")
        {
            remove(&entry.path())?;
        }
    }
    if let Some(file) = disk::regular(&plain, false)? {
        if disk::regular(&zipped, false)?.is_some() {
            file.sync_all().map_err(disk::io)?;
            start_replacement(directory, UNPACK_SYNC)?;
            remove(&zipped)?;
        }
        return finish_replacement(directory, UNPACK_SYNC);
    }
    let Some(file) = disk::regular(&zipped, false)? else {
        return Ok(());
    };
    if file.metadata().map_err(disk::io)?.len() == 0 {
        return Err(unreadable_gzip(
            &zipped,
            io::Error::new(io::ErrorKind::InvalidData, "empty gzip file"),
        ));
    }
    let mut temp = tempfile::Builder::new()
        .prefix("history.jsonl.tmp.")
        .tempfile_in(directory)
        .map_err(disk::io)?;
    let mut decoder = MultiGzDecoder::new(file);
    let mut buffer = vec![0; CHUNK];
    loop {
        if stop.is_cancelled() || cancel.is_cancelled() {
            return Err(cancelled());
        }
        let count = decoder
            .read(&mut buffer)
            .map_err(|error| unreadable_gzip(&zipped, error))?;
        if count == 0 {
            break;
        }
        temp.write_all(&buffer[..count]).map_err(disk::io)?;
    }
    temp.as_file().sync_all().map_err(disk::io)?;
    temp.persist(&plain)
        .map_err(|error| disk::io(error.error))?;
    start_replacement(directory, UNPACK_SYNC)?;
    remove(&zipped)?;
    finish_replacement(directory, UNPACK_SYNC)
}

fn unreadable_gzip(path: &Path, error: io::Error) -> crate::boundary::GatewayError {
    let mut failure = disk::io(error);
    failure.detail = format!(
        "archived history at {} is unreadable: {} — the session was left untouched in the archive; repair or remove the damaged .gz there to restore it",
        path.display(),
        failure.detail
    );
    failure
}

struct Candidate {
    path: PathBuf,
    file: File,
    plain_key: String,
    zipped: Option<(File, String)>,
    bytes: u64,
}

impl Candidate {
    fn open(path: PathBuf) -> Result<Option<Self>> {
        if disk::directory(&path)?.is_none() {
            return Ok(None);
        }
        let Some(file) = disk::regular(&path.join(HISTORY), false)? else {
            finish_replacement(&path, COMPRESS_SYNC)?;
            return Ok(None);
        };
        let metadata = file.metadata().map_err(disk::io)?;
        let zipped = disk::regular(&path.join(GZIP), false)?
            .map(|file| {
                let key = disk::file_key(&file.metadata().map_err(disk::io)?);
                Ok((file, key))
            })
            .transpose()?;
        if zipped.is_none() && metadata.len() < MIN_BYTES {
            return Ok(None);
        }
        Ok(Some(Self {
            path,
            file,
            plain_key: disk::file_key(&metadata),
            zipped,
            bytes: metadata.len(),
        }))
    }
}

struct Prepared {
    path: PathBuf,
    plain_key: String,
    source_bytes: u64,
    representation: Representation,
}

enum Representation {
    New(PathBuf),
    Identical(String),
}

fn same_content(
    mut plain: File,
    mut zipped: MultiGzDecoder<File>,
    check: &impl Fn() -> Result<()>,
) -> Result<bool> {
    let mut left = vec![0; CHUNK];
    let mut right = vec![0; CHUNK];
    loop {
        check()?;
        let size = plain.read(&mut left).map_err(disk::io)?;
        if size == 0 {
            return Ok(zipped.read(&mut right[..1]).map_err(disk::io)? == 0);
        }
        let mut read = 0;
        while read < size {
            let count = zipped.read(&mut right[read..size]).map_err(disk::io)?;
            if count == 0 {
                return Ok(false);
            }
            read += count;
        }
        if left[..size] != right[..size] {
            return Ok(false);
        }
    }
}

fn prepare(
    candidate: Candidate,
    stop: CancellationToken,
    cancel: CancellationToken,
) -> Result<Option<Prepared>> {
    let Candidate {
        path,
        mut file,
        plain_key,
        zipped,
        bytes,
    } = candidate;
    let check = || {
        if stop.is_cancelled() || cancel.is_cancelled() {
            Err(cancelled())
        } else {
            Ok(())
        }
    };
    let representation = if let Some((zipped, key)) = zipped {
        match same_content(file, MultiGzDecoder::new(zipped), &check) {
            Ok(true) => Representation::Identical(key),
            Ok(false) => {
                tracing::warn!(path = %path.display(), "archive contains unequal history representations");
                return Ok(None);
            }
            Err(error) if error.kind == crate::boundary::ErrorKind::Cancelled => return Err(error),
            Err(error) => {
                tracing::warn!(path = %path.display(), %error, "archive has unreadable secondary history");
                return Ok(None);
            }
        }
    } else {
        // Staging in the archive root lets a concurrent restore move the session without moving the staging file.
        let staging = path
            .parent()
            .expect("archive entry has a parent")
            .join(".compress");
        disk::mkdir(&staging)?;
        let mut tmp = tempfile::Builder::new()
            .prefix("history-")
            .tempfile_in(staging)
            .map_err(disk::io)?;
        let mut encoder = GzEncoder::new(&mut tmp, Compression::default());
        let mut buffer = vec![0; CHUNK];
        loop {
            check()?;
            let count = file.read(&mut buffer).map_err(disk::io)?;
            if count == 0 {
                break;
            }
            encoder.write_all(&buffer[..count]).map_err(disk::io)?;
        }
        encoder.finish().map_err(disk::io)?;
        tmp.as_file().sync_all().map_err(disk::io)?;
        use std::io::Seek;
        file.rewind().map_err(disk::io)?;
        if !same_content(
            file,
            MultiGzDecoder::new(tmp.reopen().map_err(disk::io)?),
            &check,
        )? {
            return Err(disk::io(io::Error::other(
                "gzip validation changed archive history bytes",
            )));
        }
        let (_, temporary) = tmp.keep().map_err(|error| disk::io(error.error))?;
        Representation::New(temporary)
    };
    Ok(Some(Prepared {
        path,
        plain_key,
        source_bytes: bytes,
        representation,
    }))
}

fn install(prepared: Prepared) -> Result<(usize, u64)> {
    let temporary = prepared.temporary();
    let result = install_archive(prepared);
    if let Some(path) = temporary {
        remove(&path)
            .inspect_err(|error| tracing::warn!(%error, "could not clean compression output"))?;
    }
    result
}

impl Prepared {
    fn temporary(&self) -> Option<PathBuf> {
        match &self.representation {
            Representation::New(path) => Some(path.clone()),
            Representation::Identical(_) => None,
        }
    }
}

fn install_archive(prepared: Prepared) -> Result<(usize, u64)> {
    let Prepared {
        path,
        plain_key,
        source_bytes,
        representation,
    } = prepared;
    let plain = path.join(HISTORY);
    let zipped = path.join(GZIP);
    let same_plain = disk::regular(&plain, false)?
        .map(|file| {
            file.metadata()
                .map(|m| disk::file_key(&m))
                .map_err(disk::io)
        })
        .transpose()?;
    if same_plain.as_ref() != Some(&plain_key) {
        return Ok((0, 0));
    }
    let committed = match representation {
        Representation::New(tmp) => {
            if disk::regular(&zipped, false)?.is_some() {
                return Ok((0, 0));
            }
            disk::rename_new(&tmp, &zipped)?;
            start_replacement(&path, COMPRESS_SYNC)?;
            1
        }
        Representation::Identical(key) => {
            let Some(file) = disk::regular(&zipped, false)? else {
                return Ok((0, 0));
            };
            if disk::file_key(&file.metadata().map_err(disk::io)?) != key {
                return Ok((0, 0));
            }
            file.sync_all().map_err(disk::io)?;
            start_replacement(&path, COMPRESS_SYNC)?;
            0
        }
    };
    remove(&plain)?;
    finish_replacement(&path, COMPRESS_SYNC)?;
    Ok((committed, source_bytes))
}

pub(super) async fn compress(
    store: &Store,
    budget: ArchiveBudget,
    cancel: &CancellationToken,
) -> Result<usize> {
    let owner = store.clone();
    let command = cancel.clone();
    let worker = store.jobs.register(cancel, |actors| {
        actors.spawn(async move { compress_owned(&owner, budget, &command).await })
    })?;
    worker.await.map_err(|error| {
        crate::boundary::GatewayError::new(
            crate::boundary::ErrorKind::Internal,
            format!("archive compression worker failed: {error}"),
        )
    })?
}

async fn compress_owned(
    store: &Store,
    budget: ArchiveBudget,
    cancel: &CancellationToken,
) -> Result<usize> {
    let Some(root) = store.area(StorageArea::Archived) else {
        return Ok(0);
    };
    let mut names = scan::directories(store.jobs.clone(), root.clone(), cancel.clone()).await?;
    let mut committed = 0;
    let mut source_bytes = 0;
    while budget.allows_next(committed, source_bytes) {
        let Some(name) = names.next().await else {
            break;
        };
        let name = name?;
        let path = root.join(&name);
        let candidate = store
            .at(&name, cancel, move |_| Candidate::open(path))
            .await;
        let round = async {
            let Some(candidate) = candidate? else {
                return Ok((0, 0));
            };
            let stop = store.jobs.stop.clone();
            let command = cancel.clone();
            let prepared = store
                .jobs
                .background(cancel, move || prepare(candidate, stop, command))
                .await?;
            let Some(prepared) = prepared else {
                return Ok((0, 0));
            };
            let owner = store.clone();
            let id = name.clone();
            let temporary = prepared.temporary();
            let result = store
                .at(&name, cancel, move |state| {
                    owner.check_move_write(state, &id)?;
                    install(prepared)
                })
                .await;
            if let Some(path) = temporary {
                match tokio::task::spawn_blocking(move || remove(&path)).await {
                    Ok(Ok(())) => {}
                    error => tracing::warn!(?error, "could not clean archive compression staging"),
                }
            }
            result
        }
        .await;
        match round {
            Ok((files, bytes)) => {
                committed += files;
                source_bytes += bytes;
            }
            Err(error) if error.kind == crate::boundary::ErrorKind::Cancelled => return Err(error),
            Err(error) => {
                tracing::warn!(session_id = %name, %error, "archive compression failed");
            }
        }
    }
    Ok(committed)
}

#[cfg(test)]
mod tests;
