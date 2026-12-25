//! File, memory, spill and SQLite storage for the gateway.

mod archive;
pub mod cutback;
pub mod database;
mod disk;
mod executor;
mod json;
pub(crate) use json::{
    current_fork_readable, memory_pending as pending_recovery_fields, metadata_fields,
};
mod scan;
mod session;
mod spill;
#[cfg(test)]
mod tests;

use std::{fs, sync::Arc};

use async_trait::async_trait;

use crate::boundary::storage::{Database, HistorySource, SessionStore, SpillStore, StoredSession};
use crate::boundary::{CancellationToken, Document, Result, Shutdown, config::Paths};
pub use session::{
    AppendAttempt, AppendOutcome, AppendRecovery, AppendTicket, ArchiveEntry, ForkPublishTicket,
    ForkStage, HistoryBoundary, MoveDirection, MoveDisposition, MoveReceipt, MoveSettlement,
    PendingAppend, PublicationKind, PublicationReceipt, SessionPresence, SessionSummary,
    TrackedHistory,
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
    pub audit_writer: Arc<dyn Database>,
    pub audit_witness: Arc<dyn Database>,
    pub memory_db: Arc<dyn Database>,
    pub memory_reads: Arc<dyn Database>,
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

    pub async fn history_boundary(
        &self,
        backend: SessionBackend,
        session: &StoredSession,
        cancel: &CancellationToken,
    ) -> Result<HistoryBoundary> {
        self.backend(backend)
            .history_boundary(session, cancel)
            .await
    }

    pub async fn compare_and_append(
        &self,
        backend: SessionBackend,
        session: &StoredSession,
        expected: &HistoryBoundary,
        records: Vec<Document>,
        cancel: &CancellationToken,
    ) -> Result<()> {
        self.backend(backend)
            .compare_and_append(
                session,
                expected,
                records.into_iter().map(Into::into).collect(),
                cancel,
            )
            .await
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

    pub async fn creations(
        &self,
        backend: SessionBackend,
        area: crate::boundary::storage::StorageArea,
        cancel: CancellationToken,
    ) -> Result<crate::boundary::ResultStream<crate::boundary::storage::StoredSummary>> {
        self.backend(backend).creations(area, cancel).await
    }

    pub(crate) fn trace_history(&self) -> Arc<dyn HistorySource> {
        Arc::new(scan::TraceHistory(self.file_backend.clone()))
    }

    pub async fn pending_publication(
        &self,
        id: &str,
        cancel: &CancellationToken,
    ) -> Result<Option<PublicationReceipt>> {
        self.file_backend.pending_publication(id, cancel).await
    }

    /// Discovers unconfirmed creations and forks, independently of session resolution.
    pub async fn pending_publications(
        &self,
        cancel: CancellationToken,
    ) -> Result<crate::boundary::ResultStream<PublicationReceipt>> {
        self.file_backend.pending_publications(cancel).await
    }

    pub async fn settle_publication(
        &self,
        receipt: &PublicationReceipt,
        cancel: &CancellationToken,
    ) -> Result<Option<StoredSession>> {
        self.file_backend.settle_publication(receipt, cancel).await
    }

    pub async fn begin_move(
        &self,
        session: &StoredSession,
        direction: MoveDirection,
        cancel: &CancellationToken,
    ) -> Result<Option<MoveReceipt>> {
        self.file_backend
            .begin_move(session, direction, cancel)
            .await
    }

    pub(crate) async fn begin_move_with_operation(
        &self,
        session: &StoredSession,
        direction: MoveDirection,
        operation: uuid::Uuid,
        automatic: bool,
        cancel: &CancellationToken,
    ) -> Result<Option<MoveReceipt>> {
        self.file_backend
            .begin_move_with_operation(session, direction, operation, automatic, cancel)
            .await
    }

    pub(crate) async fn pending_move_ids(
        &self,
        cancel: &CancellationToken,
    ) -> Result<crate::boundary::ResultStream<String>> {
        self.file_backend.pending_move_ids(cancel).await
    }

    pub async fn pending_move(
        &self,
        id: &str,
        cancel: &CancellationToken,
    ) -> Result<Option<MoveReceipt>> {
        self.file_backend.pending_move(id, cancel).await
    }

    pub async fn pending_moves(
        &self,
        cancel: CancellationToken,
    ) -> Result<crate::boundary::ResultStream<MoveReceipt>> {
        self.file_backend.pending_moves(cancel).await
    }

    pub async fn move_disposition(
        &self,
        receipt: &MoveReceipt,
        cancel: &CancellationToken,
    ) -> Result<MoveDisposition> {
        self.file_backend.move_disposition(receipt, cancel).await
    }

    pub async fn retain_move_cancellation(
        &self,
        receipt: &MoveReceipt,
        cancel: &CancellationToken,
    ) -> Result<()> {
        self.file_backend
            .retain_move_cancellation(receipt, cancel)
            .await
    }

    pub async fn acknowledge_move_cancellation(
        &self,
        receipt: &MoveReceipt,
        cancel: &CancellationToken,
    ) -> Result<()> {
        self.file_backend
            .acknowledge_move_cancellation(receipt, cancel)
            .await
    }

    /// Revokes a prepared move while its original entity is still in the source area.
    pub async fn cancel_move(
        &self,
        receipt: &MoveReceipt,
        cancel: &CancellationToken,
    ) -> Result<()> {
        self.file_backend.cancel_move(receipt, cancel).await
    }

    pub async fn settle_move(
        &self,
        receipt: &MoveReceipt,
        cancel: &CancellationToken,
    ) -> Result<MoveSettlement> {
        self.file_backend.settle_move(receipt, cancel).await
    }

    pub async fn acknowledge_move(
        &self,
        receipt: &MoveReceipt,
        cancel: &CancellationToken,
    ) -> Result<bool> {
        self.file_backend.acknowledge_move(receipt, cancel).await
    }

    pub(crate) async fn acknowledge_session_move(
        &self,
        receipt: &MoveReceipt,
        cancel: &CancellationToken,
    ) -> Result<bool> {
        self.file_backend
            .acknowledge_move_with_index_policy(receipt, false, cancel)
            .await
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
        audit_writer: databases.audit_writer,
        audit_witness: databases.audit_witness,
        memory_db: databases.memory,
        memory_reads: databases.memory_reads,
        shutdown,
        spill_cleanup: files.spills,
        database_readiness,
        file_backend: files.file,
        memory_backend: files.memory,
    })
}

async fn open_files(paths: Paths, stop: CancellationToken) -> Result<FileStorage> {
    let jobs = Arc::new(executor::Jobs::new(stop.child_token()));
    let (sessions, spills, orphaned_spills) = jobs
        .run(&stop, move || {
            fs::create_dir_all(&paths.sessions).map_err(disk::io)?;
            let sessions = paths.sessions.canonicalize().map_err(disk::io)?;
            session::clean_startup(&sessions);
            fs::create_dir_all(&paths.core).map_err(disk::io)?;
            let spills = paths.core.canonicalize().map_err(disk::io)?.join("tmp");
            let orphaned_spills = match spill::clean_startup(&spills) {
                Ok(orphaned) => orphaned,
                Err(error) => {
                    tracing::warn!(%error, "could not inspect private spill staging at startup");
                    Default::default()
                }
            };
            Ok((sessions, spills, orphaned_spills))
        })
        .await?;
    let file = Arc::new(session::Store::new(Some(sessions), jobs.clone()));
    let memory = Arc::new(file.memory_peer());
    let spills = Arc::new(spill::Spills::new(spills, jobs.clone(), orphaned_spills));
    Ok(FileStorage {
        history: file.clone(),
        file,
        memory,
        spills,
        shutdown: jobs,
    })
}
