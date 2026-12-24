use std::{
    collections::HashMap,
    fs,
    io::Write,
    path::{Path, PathBuf},
    sync::{Arc, Mutex as SyncMutex},
    time::{Duration, SystemTime},
};

use async_trait::async_trait;
use tokio::sync::{Mutex, mpsc, oneshot};

use crate::boundary::storage::{SpillReport, SpillStore, SpillWriter};
use crate::boundary::{CancellationToken, ErrorKind, GatewayError, Result};

use super::{
    disk,
    executor::{Jobs, cancelled},
};

const CAP: usize = 64 * 1024 * 1024;
const RETENTION: Duration = Duration::from_secs(7 * 24 * 60 * 60);
const MAX_RETAINED: u64 = 256 * 1024 * 1024;

#[derive(Debug, Default)]
pub struct SpillSweep {
    pub expired: usize,
    pub evicted: usize,
    pub kept_bytes: u64,
}

pub(super) struct Spills {
    pub directory: PathBuf,
    jobs: Arc<Jobs>,
    orphans: Arc<HashMap<PathBuf, String>>,
}

impl Spills {
    pub fn new(directory: PathBuf, jobs: Arc<Jobs>, orphans: HashMap<PathBuf, String>) -> Self {
        Self {
            directory,
            jobs,
            orphans: Arc::new(orphans),
        }
    }

    pub async fn sweep(&self, cancel: &CancellationToken) -> Result<SpillSweep> {
        let directory = self.directory.clone();
        let stop = self.jobs.stop.clone();
        let request = cancel.clone();
        let orphans = self.orphans.clone();
        self.jobs
            .run(cancel, move || {
                sweep_policy(
                    &directory,
                    SystemTime::now(),
                    MAX_RETAINED,
                    &stop,
                    &request,
                    &orphans,
                    |path| fs::remove_file(path),
                )
            })
            .await
    }
}

#[cfg(test)]
fn sweep(
    directory: &Path,
    now: SystemTime,
    limit: u64,
    stop: &CancellationToken,
    cancel: &CancellationToken,
) -> Result<SpillSweep> {
    sweep_with(directory, now, limit, stop, cancel, |path| {
        fs::remove_file(path)
    })
}

#[cfg(test)]
fn sweep_with(
    directory: &Path,
    now: SystemTime,
    limit: u64,
    stop: &CancellationToken,
    cancel: &CancellationToken,
    remove: impl Fn(&Path) -> std::io::Result<()>,
) -> Result<SpillSweep> {
    sweep_policy(directory, now, limit, stop, cancel, &HashMap::new(), remove)
}

fn spill_entries(directory: &Path) -> Result<Option<fs::ReadDir>> {
    if disk::optional(fs::metadata(directory))?.is_some_and(|info| info.is_dir()) {
        return disk::optional(fs::read_dir(directory));
    }
    Ok(None)
}

pub(super) fn clean_startup(directory: &Path) -> Result<HashMap<PathBuf, String>> {
    let mut remaining = HashMap::new();
    let Some(entries) = spill_entries(directory)? else {
        return Ok(remaining);
    };
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) => {
                tracing::warn!(%error, "could not read orphaned spill entry");
                continue;
            }
        };
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if !name.starts_with("wing_truncated_") || !name.ends_with(".pending") {
            continue;
        }
        let info = match disk::optional(fs::symlink_metadata(entry.path())) {
            Ok(Some(info)) if info.is_file() => info,
            Ok(_) => continue,
            Err(error) => {
                tracing::warn!(path = ?entry.path(), %error, "could not inspect orphaned spill");
                continue;
            }
        };
        if let Err(error) = disk::optional(fs::remove_file(entry.path())) {
            tracing::warn!(path = ?entry.path(), %error, "could not remove orphaned spill");
            remaining.insert(entry.path(), disk::entry_id(&info));
        }
    }
    Ok(remaining)
}

fn sweep_policy(
    directory: &Path,
    now: SystemTime,
    limit: u64,
    stop: &CancellationToken,
    cancel: &CancellationToken,
    orphans: &HashMap<PathBuf, String>,
    remove: impl Fn(&Path) -> std::io::Result<()>,
) -> Result<SpillSweep> {
    let Some(entries) = spill_entries(directory)? else {
        return Ok(SpillSweep::default());
    };
    let mut sweep = SpillSweep::default();
    let mut retained = Vec::new();
    let cutoff = now.checked_sub(RETENTION).unwrap_or(SystemTime::UNIX_EPOCH);
    let mut failure = None;
    for entry in entries {
        if stop.is_cancelled() || cancel.is_cancelled() {
            return Err(cancelled());
        }
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) => {
                failure.get_or_insert(disk::io(error));
                continue;
            }
        };
        let path = entry.path();
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if !name.starts_with("wing_truncated_")
            || !(name.ends_with(".txt") || name.ends_with(".pending"))
        {
            continue;
        }
        let info = match disk::optional(fs::symlink_metadata(&path)) {
            Ok(Some(info)) => info,
            Ok(None) => continue,
            Err(error) => {
                failure.get_or_insert(error);
                continue;
            }
        };
        if !info.is_file() {
            continue;
        }
        let pending = name.ends_with(".pending");
        if pending
            && !orphans
                .get(&path)
                .is_some_and(|id| id == &disk::entry_id(&info))
        {
            continue;
        }
        let modified = match info.modified() {
            Ok(modified) => modified,
            Err(error) => {
                failure.get_or_insert(disk::io(error));
                sweep.kept_bytes = sweep.kept_bytes.saturating_add(info.len());
                continue;
            }
        };
        if pending || modified < cutoff {
            match disk::optional(remove(&path)) {
                Ok(Some(())) => sweep.expired += 1,
                Ok(None) => {}
                Err(error) => {
                    failure.get_or_insert(error);
                    sweep.kept_bytes = sweep.kept_bytes.saturating_add(info.len());
                }
            }
        } else if name.ends_with(".txt") {
            sweep.kept_bytes = sweep.kept_bytes.saturating_add(info.len());
            retained.push((modified, path, info.len()));
        }
    }
    if sweep.kept_bytes > limit {
        retained.sort_unstable();
        for (_, path, size) in retained {
            if stop.is_cancelled() || cancel.is_cancelled() {
                return Err(cancelled());
            }
            if sweep.kept_bytes <= limit {
                break;
            }
            match disk::optional(remove(&path)) {
                Ok(removed) => {
                    sweep.evicted += usize::from(removed.is_some());
                    sweep.kept_bytes -= size;
                }
                Err(error) => {
                    failure.get_or_insert(error);
                }
            }
        }
    }
    if stop.is_cancelled() || cancel.is_cancelled() {
        return Err(cancelled());
    }
    if let Some(error) = failure {
        return Err(error);
    }
    Ok(sweep)
}

struct State {
    file: Option<tempfile::NamedTempFile>,
    length: usize,
    capped: bool,
}

impl State {
    fn write(&mut self, text: &str, cap: usize) -> Result<()> {
        let file = self.file.as_mut().ok_or_else(closed)?;
        if self.capped {
            return Ok(());
        }
        let mut count = text.len().min(cap - self.length);
        while !text.is_char_boundary(count) {
            count -= 1;
        }
        let result = file.write_all(&text.as_bytes()[..count]).map_err(disk::io);
        if result.is_err() {
            self.discard()
                .inspect_err(|error| tracing::warn!(%error, "failed to discard a partial spill"))?;
        }
        result?;
        self.length += count;
        self.capped = count < text.len();
        Ok(())
    }

    fn finish(&mut self) -> Result<SpillReport> {
        let file = self.file.as_mut().ok_or_else(closed)?;
        file.flush().map_err(disk::io)?;
        file.as_file().sync_all().map_err(disk::io)?;
        let mut path = file.path().with_extension("txt");
        let mut pending = self.file.take().expect("file is present");
        loop {
            match pending.persist_noclobber(&path) {
                Ok(_) => {
                    return Ok(SpillReport {
                        path,
                        capped: self.capped,
                    });
                }
                Err(error) if error.error.kind() == std::io::ErrorKind::AlreadyExists => {
                    pending = error.file;
                    path.set_file_name(format!(
                        "wing_truncated_{}.txt",
                        uuid::Uuid::new_v4().simple()
                    ));
                }
                Err(error) => {
                    self.file = Some(error.file);
                    return Err(disk::io(error.error));
                }
            }
        }
    }

    fn discard(&mut self) -> Result<()> {
        if let Some(file) = self.file.take() {
            file.close().map_err(disk::io)?;
        }
        Ok(())
    }
}

fn closed() -> GatewayError {
    GatewayError::new(ErrorKind::Unavailable, "spill writer is closed")
}

enum Request {
    Write(String, CancellationToken, oneshot::Sender<Result<()>>),
    Finish(oneshot::Sender<Result<Delivery>>),
    Discard(oneshot::Sender<Result<()>>),
}

struct Delivery {
    report: Arc<SyncMutex<Option<SpillReport>>>,
    received: oneshot::Sender<()>,
}

impl Delivery {
    fn receive(self) -> Result<SpillReport> {
        let report = self.report.lock().unwrap().take().ok_or_else(closed)?;
        let _ = self.received.send(());
        Ok(report)
    }
}

struct Writer(mpsc::UnboundedSender<Request>);

#[async_trait]
impl SpillStore for Spills {
    async fn open(&self, cancel: &CancellationToken) -> Result<Box<dyn SpillWriter>> {
        let directory = self.directory.clone();
        let jobs = self.jobs.clone();
        let (tx, rx) = mpsc::unbounded_channel();
        let (ack, ready) = oneshot::channel();
        let open_cancel = cancel.clone();
        self.jobs.register(cancel, |actors| {
            actors.spawn(async move {
                let file = jobs
                    .run(&open_cancel, move || {
                        fs::create_dir_all(&directory).map_err(disk::io)?;
                        tempfile::Builder::new()
                            .prefix("wing_truncated_")
                            .suffix(".pending")
                            .tempfile_in(directory)
                            .map_err(disk::io)
                    })
                    .await;
                let file = match file {
                    Ok(file) => {
                        let _ = ack.send(Ok(()));
                        file
                    }
                    Err(error) => {
                        let _ = ack.send(Err(error));
                        return;
                    }
                };
                own_spill(jobs, file, rx).await;
            })
        })?;
        ready.await.map_err(|_| closed())??;
        Ok(Box::new(Writer(tx)))
    }
}

async fn own_spill(
    jobs: Arc<Jobs>,
    file: tempfile::NamedTempFile,
    mut rx: mpsc::UnboundedReceiver<Request>,
) {
    let state = Arc::new(Mutex::new(State {
        file: Some(file),
        length: 0,
        capped: false,
    }));
    loop {
        let request = tokio::select! { biased; _ = jobs.stop.cancelled() => None, entry = rx.recv() => entry };
        match request {
            Some(Request::Write(text, cancel, ack)) => {
                let mut state = state.clone().lock_owned().await;
                let result = jobs.run(&cancel, move || state.write(&text, CAP)).await;
                let _ = ack.send(result);
            }
            Some(Request::Finish(ack)) => {
                let mut guard = state.clone().lock_owned().await;
                let result = jobs
                    .run(&CancellationToken::new(), move || guard.finish())
                    .await;
                match result {
                    Ok(report) => deliver(&jobs, ack, report).await,
                    Err(error) => {
                        let _ = ack.send(Err(error));
                    }
                }
                break;
            }
            Some(Request::Discard(ack)) => {
                let _ = ack.send(cleanup(&jobs, state.clone()).await);
                break;
            }
            None => break,
        }
    }
    if let Err(error) = cleanup(&jobs, state).await {
        tracing::warn!(%error, "failed to discard incomplete spill");
    }
}

async fn deliver(jobs: &Jobs, reply: oneshot::Sender<Result<Delivery>>, report: SpillReport) {
    let shared = Arc::new(SyncMutex::new(Some(report)));
    let (received, receipt) = oneshot::channel();
    if reply
        .send(Ok(Delivery {
            report: shared.clone(),
            received,
        }))
        .is_ok()
    {
        tokio::select! {
            _ = receipt => (),
            _ = jobs.stop.cancelled() => (),
        }
    }
    let abandoned = shared.lock().unwrap().take();
    if let Some(report) = abandoned {
        cleanup_path(jobs, report.path).await;
    }
}

async fn cleanup(jobs: &Jobs, state: Arc<Mutex<State>>) -> Result<()> {
    let mut guard = state.lock_owned().await;
    jobs.cleanup(move || guard.discard()).await
}

async fn cleanup_path(jobs: &Jobs, path: PathBuf) {
    match jobs
        .cleanup(move || disk::optional(std::fs::remove_file(path)))
        .await
    {
        Ok(_) => {}
        Err(error) => tracing::warn!(%error, "failed to remove abandoned spill result"),
    }
}

#[async_trait]
impl SpillWriter for Writer {
    async fn write(&mut self, text: &str, cancel: &CancellationToken) -> Result<()> {
        if cancel.is_cancelled() {
            return Err(cancelled());
        }
        let (tx, rx) = oneshot::channel();
        self.0
            .send(Request::Write(text.into(), cancel.clone(), tx))
            .map_err(|_| closed())?;
        rx.await.map_err(|_| closed())?
    }

    async fn finish(self: Box<Self>) -> Result<SpillReport> {
        let (tx, rx) = oneshot::channel();
        self.0.send(Request::Finish(tx)).map_err(|_| closed())?;
        rx.await.map_err(|_| closed())??.receive()
    }

    async fn discard(self: Box<Self>) -> Result<()> {
        let (tx, rx) = oneshot::channel();
        self.0.send(Request::Discard(tx)).map_err(|_| closed())?;
        rx.await.map_err(|_| closed())?
    }
}

#[cfg(test)]
mod tests;
