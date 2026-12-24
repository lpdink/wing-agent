use futures_util::StreamExt;

use super::*;
use crate::{
    services::WakeService,
    storage::{MoveDirection, MoveDisposition, MoveReceipt, PublicationReceipt, Storage},
};

impl Sessions {
    pub(crate) fn install_archive_wake(&self, wake: Arc<WakeService>) -> Result<()> {
        self.core
            .archive_wake
            .set(wake)
            .map_err(|_| error(ErrorKind::Conflict, "archive Wake port already installed"))
    }

    /// Runs under the instance lock before Wake can dispatch or the HTTP gate can open.
    pub(crate) async fn recover_storage(&self, cancel: &CancellationToken) -> Result<()> {
        let Some(native) = &self.core.native else {
            return Ok(());
        };
        let storage = &native.storage;
        self.core
            .recover_pending_moves(storage, true, cancel)
            .await?;
        let mut publications = storage.pending_publications(cancel.clone()).await?;
        while let Some(result) = publications.next().await {
            match result {
                Ok(receipt) => {
                    let gate = self.core.gate(receipt.id());
                    let _guard = gate.lock(cancel).await?;
                    if let Err(err) = self
                        .core
                        .confirm_publication(storage, &receipt, cancel)
                        .await
                    {
                        tracing::error!(session_id = receipt.id(), %err, "session publication recovery remains pending");
                    }
                }
                Err(err) => tracing::error!(%err, "could not read a pending publication receipt"),
            }
            if cancel.is_cancelled() {
                return Err(error(
                    ErrorKind::Cancelled,
                    "publication recovery cancelled",
                ));
            }
        }
        if let Err(err) = storage.archive_entries(cancel).await {
            if cancel.is_cancelled() {
                return Err(err);
            }
            tracing::error!(%err, "archive index startup reconciliation failed");
        }
        Ok(())
    }
}

impl Core {
    pub(super) async fn recover_pending_moves(
        &self,
        storage: &Storage,
        startup: bool,
        cancel: &CancellationToken,
    ) -> Result<()> {
        let Some(wake) = self.archive_wake.get() else {
            return Ok(());
        };
        let mut pending = storage.pending_move_ids(cancel).await?;
        while let Some(id) = pending.next().await {
            let id = id?;
            if !valid_id(&id) {
                continue;
            }
            let gate = self.gate(&id);
            let Ok(_guard) = gate.serial.try_lock() else {
                continue;
            };
            let result = async {
                if let Some(ticket) = storage.pending_move(&id, cancel).await? {
                    let requested = if startup {
                        None
                    } else if ticket.is_automatic() {
                        Some(ticket.direction())
                    } else {
                        if storage.move_disposition(&ticket, cancel).await?
                            == MoveDisposition::Prepared
                        {
                            if ticket.direction() == MoveDirection::Archive
                                && wake
                                    .rollback_archive_cutoff(&ticket, cancel)
                                    .await?
                                    .is_none()
                            {
                                self.cancel_prepared_move(storage, wake, &ticket, None, cancel)
                                    .await?;
                            }
                            return Ok(());
                        }
                        None
                    };
                    self.recover_move(storage, &ticket, requested, cancel)
                        .await?;
                }
                Ok(())
            }
            .await;
            if let Err(err) = result {
                if cancel.is_cancelled() {
                    return Err(err);
                }
                wake.quarantine_archive(&id).await?;
                tracing::error!(session_id = id, %err, "archive recovery remains pending");
            }
        }
        if cancel.is_cancelled() {
            return Err(error(ErrorKind::Cancelled, "archive recovery cancelled"));
        }
        Ok(())
    }

    pub(super) async fn confirm_publication_locked(
        &self,
        id: &str,
        cancel: &CancellationToken,
    ) -> Result<()> {
        if let Some(native) = &self.native
            && let Some(receipt) = native.storage.pending_publication(id, cancel).await?
        {
            self.confirm_publication(&native.storage, &receipt, cancel)
                .await?;
        }
        Ok(())
    }

    pub(super) async fn confirm_publication(
        &self,
        storage: &Storage,
        receipt: &PublicationReceipt,
        cancel: &CancellationToken,
    ) -> Result<()> {
        if let Some(session) = storage.settle_publication(receipt, cancel).await? {
            let meta = self.deps.file_store.metadata(&session, cancel).await?;
            if let Some(meta) = meta {
                self.record_creation(&session.id, &meta).await;
                live::changed(&self.list, &session.id);
            }
        }
        Ok(())
    }

    pub(super) async fn recover_move(
        &self,
        storage: &Storage,
        receipt: &MoveReceipt,
        requested: Option<MoveDirection>,
        cancel: &CancellationToken,
    ) -> Result<bool> {
        let wake = self
            .archive_wake
            .get()
            .ok_or_else(|| error(ErrorKind::Unavailable, "archive Wake port is unavailable"))?;
        let state = storage.move_disposition(receipt, cancel).await?;
        let id = receipt.id();
        let archive = receipt.direction() == MoveDirection::Archive;
        if state == MoveDisposition::Cancelling
            || (state == MoveDisposition::Prepared && requested != Some(receipt.direction()))
        {
            let through = if archive {
                wake.rollback_archive_cutoff(receipt, cancel).await?
            } else {
                None
            };
            self.cancel_prepared_move(storage, wake, receipt, through, cancel)
                .await?;
            return Ok(false);
        }
        if state != MoveDisposition::Acknowledging {
            let mut replay_wake = archive;
            if archive {
                if state == MoveDisposition::Prepared {
                    if let Err(failure) = wake.prepare_archive_move(receipt, cancel).await {
                        // The failure alone cannot distinguish a missing freeze from a lost receipt.
                        let recovery = CancellationToken::new();
                        match wake.rollback_archive_cutoff(receipt, &recovery).await {
                            Ok(None) => {
                                self.cancel_prepared_move(storage, wake, receipt, None, &recovery)
                                    .await?;
                                if failure.kind == ErrorKind::TimedOut {
                                    return Err(error(ErrorKind::Unavailable, failure.detail));
                                }
                            }
                            Ok(Some(_)) => (),
                            Err(err) => {
                                tracing::error!(session_id = id, operation = %receipt.operation(), %err,
                                "could not verify Wake freeze after archive preparation failed")
                            }
                        }
                        return Err(failure);
                    }
                } else if wake
                    .archive_operation_cutoff(id, receipt.operation(), cancel)
                    .await?
                    .is_none()
                {
                    wake.quarantine_archive(id).await?;
                    if !receipt.is_legacy() {
                        return Err(error(
                            ErrorKind::WriteUncertain,
                            "installed archive lacks its original Wake cutoff",
                        ));
                    }
                    wake.verify_legacy_archive_idle(id, cancel).await?;
                    replay_wake = false;
                }
            }
            let settled = storage.settle_move(receipt, cancel).await?;
            if !settled.index_updated {
                return Err(error(
                    ErrorKind::Unavailable,
                    "archive move index update is pending",
                ));
            }
            if replay_wake {
                wake.replay_archive_move(receipt, cancel).await.map_err(|err| {
                    tracing::error!(session_id = id, operation = %receipt.operation(), %err, "archive Wake cleanup failed");
                    error(err.kind, "archive committed but Wake cleanup failed; retry archive")
                })?;
                self.deps.cache.clear(id, cancel).await?;
            } else if let Some(at) = receipt.restore_at() {
                let store = &self.deps.file_store;
                let mut meta = store
                    .metadata(&settled.session, cancel)
                    .await?
                    .unwrap_or_default();
                put(&mut meta, "last_interaction", at.into());
                store.save_metadata(&settled.session, meta, cancel).await?;
            }
        }
        storage.acknowledge_session_move(receipt, cancel).await?;
        wake.release_archive_quarantine(id);
        if archive
            && !receipt.is_legacy()
            && let Some(ops) = &self.bridges.ops
        {
            ops.metrics.session_archived(receipt.is_automatic());
        }
        self.notify_archive(id);
        Ok(true)
    }

    async fn cancel_prepared_move(
        &self,
        storage: &Storage,
        wake: &WakeService,
        receipt: &MoveReceipt,
        through: Option<i64>,
        cancel: &CancellationToken,
    ) -> Result<()> {
        let id = receipt.id();
        let operation = receipt.operation();
        storage.retain_move_cancellation(receipt, cancel).await?;
        if let Some(through) = through {
            wake.release_rolled_back_archive(id, operation, through)
                .await?;
        }
        storage
            .acknowledge_move_cancellation(receipt, cancel)
            .await?;
        wake.clear_archive_preparation(id, operation);
        wake.release_archive_quarantine(id);
        live::changed(&self.list, id);
        Ok(())
    }
}
