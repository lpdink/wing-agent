use std::sync::atomic::Ordering;

use uuid::Uuid;

use crate::boundary::{CancellationToken, ErrorKind, GatewayError, Result};

use super::{
    ArchiveCancellation, ArchiveFence, LOSS_LIMIT, Local, MAX_SESSION_ID_BYTES, WakeService,
    invalid, not_found, store::VerifiedArchive,
};

impl Local {
    pub(super) fn revoke_archive_work(&mut self, sid: &str, through: i64) {
        for (scope, flag) in &self.queued {
            if scope.source == sid
                && let Some(flag) = flag.upgrade()
            {
                flag.store(true, Ordering::Release);
            }
        }
        self.queued.retain(|scope, _| scope.source != sid);
        for check in self.checking.values_mut() {
            if check.target == sid || check.source.as_deref() == Some(sid) {
                check.revoked = true;
            }
        }
        for (&id, attempt) in &self.in_flight {
            if id <= through && (attempt.target == sid || attempt.source.as_deref() == Some(sid)) {
                attempt.cancel.cancel();
            }
        }
    }
}

impl WakeService {
    /// Returns a boundary over committed Wake registration IDs.
    /// The move owner retains it with the operation and guards later admission for that SID.
    pub async fn archive_wake_cutoff(&self, cancel: &CancellationToken) -> Result<i64> {
        let _serial = tokio::select! {
            biased;
            () = cancel.cancelled() => return Err(GatewayError::new(ErrorKind::Cancelled, "archive Wake cutoff cancelled")),
            serial = self.mutation.lock() => serial,
        };
        self.store.archive_wake_cutoff(cancel).await
    }

    /// Replays a recorded operation after the move owner verifies the same archive with S2.
    /// A missing receipt leaves the database and Wake admission untouched.
    pub async fn replay_verified_archive(
        &self,
        sid: &str,
        operation: Uuid,
        through: i64,
    ) -> Result<usize> {
        self.apply_verified_archive(sid, operation, through, false)
            .await
    }

    /// Settles Wake work for an archive that the move owner has verified against S2.
    /// The caller holds the same SID's move ownership, checks the physical object and direction,
    /// and supplies the original durable operation and cutoff even when no Wake row was committed.
    /// An exact completed receipt returns the original cancellation count on retry.
    pub async fn cancel_verified_archive(
        &self,
        sid: &str,
        operation: Uuid,
        through: i64,
    ) -> Result<usize> {
        self.apply_verified_archive(sid, operation, through, true)
            .await
    }

    async fn apply_verified_archive(
        &self,
        sid: &str,
        operation: Uuid,
        through: i64,
        allow_missing: bool,
    ) -> Result<usize> {
        if sid.is_empty()
            || sid.trim() != sid
            || sid.len() > MAX_SESSION_ID_BYTES
            || operation.is_nil()
            || through < 0
        {
            return Err(invalid(
                "archive Wake cleanup requires a canonical SID, operation and cutoff",
            ));
        }
        let _serial = self.mutation.lock().await;
        let archive = ArchiveCancellation::new(sid, operation);
        let fence = ArchiveFence::Verified { operation, through };
        let existing = self.store.verified_archive(&archive, through).await?;
        match existing {
            VerifiedArchive::Completed(count) => {
                self.finish_archive(sid, fence);
                return Ok(count);
            }
            VerifiedArchive::Conflict => return Err(archive_conflict()),
            VerifiedArchive::Missing if !allow_missing => {
                return Err(not_found(
                    "no Wake receipt for the verified archive operation",
                ));
            }
            _ => {}
        }
        {
            let mut local = self.local();
            if local.archives.iter().any(|(owner, fence)| {
                owner != sid && matches!(fence, ArchiveFence::Verified { operation: existing, .. } if *existing == operation)
            }) {
                return Err(archive_conflict());
            }
            match local.archives.get(sid) {
                Some(current) if *current == fence => {}
                Some(ArchiveFence::Unverified) if matches!(existing, VerifiedArchive::Pending) => {}
                Some(_) => return Err(archive_conflict()),
                None if local.archives.len() >= LOSS_LIMIT => {
                    return Err(GatewayError::new(
                        ErrorKind::Overloaded,
                        "archive cancellation ledger exceeds capacity",
                    ));
                }
                None => {}
            }
            local.archives.insert(sid.to_owned(), fence);
            local.revoke_archive_work(sid, through);
        }
        self.activity.advance();
        let result = self
            .complete_verified_archive(&archive, through, existing)
            .await;
        match result {
            Ok(count) => {
                self.finish_archive(sid, fence);
                Ok(count)
            }
            Err(error) => {
                tracing::warn!(session_id = sid, %operation, ?error, "wake: verified archive cancellation could not be confirmed");
                Err(error)
            }
        }
    }

    async fn complete_verified_archive(
        &self,
        archive: &ArchiveCancellation,
        through: i64,
        existing: VerifiedArchive,
    ) -> Result<usize> {
        if matches!(existing, VerifiedArchive::Missing) {
            let stored = match self.store.remember_verified_archive(archive, through).await {
                Err(error) if error.kind == ErrorKind::WriteUncertain => {
                    self.metrics.write_lost();
                    match self.store.verified_archive(archive, through).await? {
                        VerifiedArchive::Missing => return Err(error),
                        state => state,
                    }
                }
                result => result.inspect_err(|_| self.metrics.write_lost())?,
            };
            match stored {
                VerifiedArchive::Pending => {}
                VerifiedArchive::Completed(count) => return Ok(count),
                _ => return Err(archive_conflict()),
            }
        }
        let (result, _) = self.store.settle_archive(archive, through, true).await;
        match result {
            Err(error) if error.kind == ErrorKind::WriteUncertain => {
                self.metrics.write_lost();
                match self.store.verified_archive(archive, through).await? {
                    VerifiedArchive::Completed(count) => Ok(count),
                    VerifiedArchive::Conflict => Err(archive_conflict()),
                    _ => Err(error),
                }
            }
            result => result.inspect_err(|_| self.metrics.write_lost()),
        }
    }
}

fn archive_conflict() -> GatewayError {
    GatewayError::new(
        ErrorKind::Conflict,
        "archive Wake receipt does not match the scope or operation",
    )
}
