//! File, memory, spill and SQLite storage for the gateway.

mod archive;
pub mod database;
mod disk;
mod executor;
mod json;
mod scan;
mod session;
mod spill;
#[cfg(test)]
mod tests;

use std::{fs, sync::Arc};

use async_trait::async_trait;

use crate::boundary::storage::{Database, HistorySource, SessionStore, SpillStore, StoredSession};
use crate::boundary::{CancellationToken, Result, Shutdown, config::Paths};
pub use session::{
    AppendAttempt, AppendOutcome, AppendRecovery, AppendTicket, ArchiveEntry, ForkPublishTicket,
    ForkStage, PendingAppend, SessionPresence, SessionSummary, TrackedHistory,
};
pub use spill::SpillSweep;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SessionBackend {
    File,
    Memory,
}

pub struct Storage {
    pub file: Arc<dyn SessionStore>,
    pub memory: Arc<dyn SessionStore>,
    pub spills: Arc<dyn SpillStore>,
    pub history: Arc<dyn HistorySource>,
    pub db: Arc<dyn Database>,
    pub usage_reads: Arc<dyn Database>,
    pub memory_db: Arc<dyn Database>,
    pub shutdown: Arc<dyn Shutdown>,
    spill_cleanup: Arc<spill::Spills>,
    database_readiness: database::DatabaseReadiness,
    file_backend: Arc<session::Store>,
    memory_backend: Arc<session::Store>,
}

impl Storage {
    fn backend(&self, backend: SessionBackend) -> &session::Store {
        match backend {
            SessionBackend::File => &self.file_backend,
            SessionBackend::Memory => &self.memory_backend,
        }
    }

    pub async fn begin_fork(
        &self,
        backend: SessionBackend,
        id: &str,
        cancel: &CancellationToken,
    ) -> Result<ForkStage> {
        self.backend(backend).begin_fork(id, cancel).await
    }

    pub async fn tracked_history(
        &self,
        backend: SessionBackend,
        session: &StoredSession,
        cancel: &CancellationToken,
    ) -> Result<TrackedHistory> {
        self.backend(backend).tracked_history(session, cancel).await
    }

    pub async fn verify_append(
        &self,
        backend: SessionBackend,
        session: &StoredSession,
        ticket: &AppendTicket,
        cancel: &CancellationToken,
    ) -> Result<AppendOutcome> {
        self.backend(backend)
            .verify_append(session, ticket, cancel)
            .await
    }

    pub async fn pending_append(
        &self,
        backend: SessionBackend,
        session: &StoredSession,
        cancel: &CancellationToken,
    ) -> Result<Option<PendingAppend>> {
        self.backend(backend).pending_append(session, cancel).await
    }

    pub async fn recover_append(
        &self,
        backend: SessionBackend,
        session: &StoredSession,
        candidate: &PendingAppend,
        action: AppendRecovery,
        cancel: &CancellationToken,
    ) -> Result<AppendOutcome> {
        self.backend(backend)
            .recover_append(session, candidate, action, cancel)
            .await
    }

    pub async fn summary(
        &self,
        backend: SessionBackend,
        session: &StoredSession,
        cancel: &CancellationToken,
    ) -> Result<Option<SessionSummary>> {
        self.backend(backend).summary(session, cancel).await
    }

    pub async fn presence(
        &self,
        backend: SessionBackend,
        id: &str,
        cancel: &CancellationToken,
    ) -> Result<SessionPresence> {
        self.backend(backend).presence(id, cancel).await
    }

    pub async fn archive_entries(&self, cancel: &CancellationToken) -> Result<Vec<ArchiveEntry>> {
        self.file_backend.archive_entries(cancel).await
    }

    pub fn database_ready(&self) -> bool {
        self.database_readiness.is_ready()
    }

    pub fn database_readiness(&self) -> database::DatabaseReadiness {
        self.database_readiness.clone()
    }

    pub async fn sweep_spills(&self, cancel: &CancellationToken) -> Result<SpillSweep> {
        self.spill_cleanup.sweep(cancel).await
    }
}

struct FileStorage {
    file: Arc<session::Store>,
    memory: Arc<session::Store>,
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
/// To abandon startup while holding the locks, cancel `stop` and await this same future.
pub async fn open(paths: Paths, stop: CancellationToken) -> Result<Storage> {
    if stop.is_cancelled() {
        return Err(executor::cancelled());
    }
    let lifetime = stop.child_token();
    let startup = lifetime.clone().drop_guard();
    let (send, ready) = tokio::sync::oneshot::channel();
    let (taken, accepted) = tokio::sync::oneshot::channel();
    tokio::spawn(async move {
        match open_owned(paths, lifetime.clone()).await {
            Ok(storage) => {
                let shutdown = storage.shutdown.clone();
                let abandoned = send.send(Ok(storage)).is_err()
                    || tokio::select! {
                        _ = lifetime.cancelled() => true,
                        result = accepted => result.is_err(),
                    };
                if abandoned && let Err(error) = shutdown.shutdown().await {
                    tracing::error!(%error, "abandoned storage startup failed to shut down");
                }
            }
            Err(error) => {
                let _ = send.send(Err(error));
            }
        }
    });
    let storage = ready.await.map_err(|error| {
        let mut failure = crate::boundary::GatewayError::new(
            crate::boundary::ErrorKind::Internal,
            "storage startup task failed",
        );
        failure.source = Some(error.into());
        failure
    })??;
    if stop.is_cancelled() {
        let _ = taken.send(());
        storage.shutdown.shutdown().await?;
        return Err(executor::cancelled());
    }
    let _ = taken.send(());
    startup.disarm();
    Ok(storage)
}

async fn open_owned(paths: Paths, lifetime: CancellationToken) -> Result<Storage> {
    let files = open_files(paths.clone(), lifetime.clone()).await?;
    let databases = match database::open(paths.core, lifetime.clone()).await {
        Ok(databases) => databases,
        Err(error) => {
            files.shutdown.shutdown().await?;
            return Err(error);
        }
    };
    let database_readiness = databases.database_readiness();
    let shutdown = Arc::new(Owners {
        stop: lifetime.clone(),
        files: files.shutdown,
        databases: databases.shutdown,
    });
    if lifetime.is_cancelled() {
        shutdown.shutdown().await?;
        return Err(executor::cancelled());
    }
    Ok(Storage {
        file: files.file.clone(),
        memory: files.memory.clone(),
        spills: files.spills.clone(),
        history: files.history,
        db: databases.main,
        usage_reads: databases.usage_reads,
        memory_db: databases.memory,
        shutdown,
        spill_cleanup: files.spills,
        database_readiness,
        file_backend: files.file,
        memory_backend: files.memory,
    })
}

async fn open_files(paths: Paths, stop: CancellationToken) -> Result<FileStorage> {
    let jobs = Arc::new(executor::Jobs::new(stop.child_token()));
    let (sessions, spills) = jobs
        .run(&stop, move || {
            fs::create_dir_all(&paths.sessions).map_err(disk::io)?;
            let sessions = paths.sessions.canonicalize().map_err(disk::io)?;
            session::clean_startup(&sessions);
            fs::create_dir_all(&paths.core).map_err(disk::io)?;
            let spills = paths.core.canonicalize().map_err(disk::io)?.join("tmp");
            Ok((sessions, spills))
        })
        .await?;
    let file = Arc::new(session::Store::new(Some(sessions), jobs.clone()));
    let memory = Arc::new(file.memory_peer());
    let spills = Arc::new(spill::Spills::new(spills, jobs.clone()));
    Ok(FileStorage {
        history: file.clone(),
        file,
        memory,
        spills,
        shutdown: jobs,
    })
}
