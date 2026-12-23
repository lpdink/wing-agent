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
        let mut moves = storage.pending_moves(cancel.clone()).await?;
        while let Some(result) = moves.next().await {
            match result {
                Ok(receipt) => {
                    let gate = self.core.gate(receipt.id());
                    let _guard = gate.lock(cancel).await?;
                    if let Err(err) = self
                        .core
                        .recover_move(storage, &receipt, None, cancel)
                        .await
                    {
                        tracing::error!(session_id = receipt.id(), operation = %receipt.operation(), %err, "archive recovery remains pending");
                    }
                }
                Err(err) => tracing::error!(%err, "could not read a pending move receipt"),
            }
            if cancel.is_cancelled() {
                return Err(error(ErrorKind::Cancelled, "archive recovery cancelled"));
            }
        }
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
        Ok(())
    }
}

impl Core {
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
        let archive = receipt.direction() == MoveDirection::Archive;
        if state == MoveDisposition::Cancelling
            || (state == MoveDisposition::Prepared && requested != Some(receipt.direction()))
        {
            let through = if archive {
                wake.rollback_archive_cutoff(receipt, cancel).await?
            } else {
                None
            };
            storage.retain_move_cancellation(receipt, cancel).await?;
            if let Some(through) = through {
                wake.release_rolled_back_archive(receipt.id(), receipt.operation(), through)
                    .await?;
            }
            wake.clear_archive_preparation(receipt.id(), receipt.operation());
            storage
                .acknowledge_move_cancellation(receipt, cancel)
                .await?;
            return Ok(false);
        }
        if archive {
            if state == MoveDisposition::Prepared {
                wake.prepare_archive_move(receipt, cancel).await?;
            } else if wake
                .archive_operation_cutoff(receipt.id(), receipt.operation(), cancel)
                .await?
                .is_none()
            {
                return Err(error(
                    ErrorKind::WriteUncertain,
                    "installed archive lacks its original Wake cutoff",
                ));
            }
        }
        let settled = storage.settle_move(receipt, cancel).await?;
        if !settled.index_updated {
            return Err(error(
                ErrorKind::Unavailable,
                "archive move index update is pending",
            ));
        }
        if archive {
            wake.replay_archive_move(receipt, cancel).await.map_err(|err| {
                tracing::error!(session_id = receipt.id(), operation = %receipt.operation(), %err, "archive Wake cleanup failed");
                error(err.kind, "archive committed but Wake cleanup failed; retry archive")
            })?;
            self.deps.cache.clear(receipt.id(), cancel).await?;
        } else {
            let store = &self.deps.file_store;
            let mut meta = store
                .metadata(&settled.session, cancel)
                .await?
                .unwrap_or_default();
            if let Some(at) = receipt.restore_at()
                && str_field(&meta, "last_interaction") != Some(at)
            {
                put(&mut meta, "last_interaction", at.into());
                store.save_metadata(&settled.session, meta, cancel).await?;
            }
        }
        storage.acknowledge_move(receipt, cancel).await?;
        self.notify_archive(receipt.id());
        Ok(true)
    }
}
