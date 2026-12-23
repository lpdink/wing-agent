//! File, memory, spill and SQLite storage for the gateway.

mod archive;
pub mod database;
mod disk;
mod executor;
mod scan;
mod session;
mod spill;
#[cfg(test)]
mod tests;

use std::{fs, sync::Arc};

use async_trait::async_trait;

use crate::boundary::storage::{Database, HistorySource, SessionStore, SpillStore};
use crate::boundary::{CancellationToken, Result, Shutdown, config::Paths};
pub use spill::SpillSweep;

pub struct Storage {
    pub file: Arc<dyn SessionStore>,
    pub memory: Arc<dyn SessionStore>,
    pub spills: Arc<dyn SpillStore>,
    pub history: Arc<dyn HistorySource>,
    pub db: Arc<dyn Database>,
    pub memory_db: Arc<dyn Database>,
    pub shutdown: Arc<dyn Shutdown>,
    spill_cleanup: Arc<spill::Spills>,
}

impl Storage {
    pub async fn sweep_spills(&self, cancel: &CancellationToken) -> Result<SpillSweep> {
        self.spill_cleanup.sweep(cancel).await
    }
}

struct FileStorage {
    file: Arc<dyn SessionStore>,
    memory: Arc<dyn SessionStore>,
    spills: Arc<spill::Spills>,
    history: Arc<dyn HistorySource>,
    shutdown: Arc<dyn Shutdown>,
}

struct Owners {
    stop: CancellationToken,
    files: Arc<dyn Shutdown>,
    databases: Arc<dyn Shutdown>,
}

#[async_trait]
impl Shutdown for Owners {
    async fn shutdown(&self) -> Result<()> {
        self.stop.cancel();
        let (files, databases) = tokio::join!(self.files.shutdown(), self.databases.shutdown());
        if let (Err(_), Err(error)) = (&files, &databases) {
            tracing::error!(%error, "SQLite also failed to shut down");
        }
        files.and(databases)
    }
}

impl Drop for Owners {
    fn drop(&mut self) {
        self.stop.cancel();
    }
}

/// The caller holds the instance locks and owns the shutdown ordering of the consumers.
pub async fn open(paths: Paths, stop: CancellationToken) -> Result<Storage> {
    let lifetime = stop.child_token();
    let startup = lifetime.clone().drop_guard();
    let files = open_files(paths.clone(), lifetime.clone()).await?;
    let databases = match database::open(paths.core, lifetime.clone()).await {
        Ok(databases) => databases,
        Err(error) => {
            files.shutdown.shutdown().await?;
            return Err(error);
        }
    };
    let shutdown = Arc::new(Owners {
        stop: lifetime.clone(),
        files: files.shutdown,
        databases: databases.shutdown,
    });
    if lifetime.is_cancelled() {
        shutdown.shutdown().await?;
        return Err(executor::cancelled());
    }
    startup.disarm();
    Ok(Storage {
        file: files.file,
        memory: files.memory,
        spills: files.spills.clone(),
        history: files.history,
        db: databases.main,
        memory_db: databases.memory,
        shutdown,
        spill_cleanup: files.spills,
    })
}

async fn open_files(paths: Paths, stop: CancellationToken) -> Result<FileStorage> {
    let jobs = Arc::new(executor::Jobs::new(stop.child_token()));
    let (sessions, spills) = jobs
        .run(&stop, move || {
            fs::create_dir_all(&paths.sessions).map_err(disk::io)?;
            let sessions = paths.sessions.canonicalize().map_err(disk::io)?;
            fs::create_dir_all(&paths.core).map_err(disk::io)?;
            let spills = paths.core.canonicalize().map_err(disk::io)?.join("tmp");
            Ok((sessions, spills))
        })
        .await?;
    let file = Arc::new(session::Store::new(Some(sessions), jobs.clone()));
    let spills = Arc::new(spill::Spills::new(spills, jobs.clone()));
    Ok(FileStorage {
        history: file.clone(),
        file,
        memory: Arc::new(session::Store::new(None, jobs.clone())),
        spills,
        shutdown: jobs,
    })
}
