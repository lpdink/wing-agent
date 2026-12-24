use std::sync::atomic::Ordering;

use uuid::Uuid;

use crate::{
    boundary::{CancellationToken, ErrorKind, GatewayError, Result},
    storage::{MoveDirection, MoveReceipt},
};

use super::{
    ArchiveCancellation, ArchiveFence, LOSS_LIMIT, Local, MAX_SESSION_ID_BYTES, Resource,
    WakeService, invalid, not_found,
    store::{ArchiveFreeze, VerifiedArchive},
};

#[derive(Clone, Copy)]
pub(super) struct FreezeAttempt {
    pub(super) operation: Uuid,
    known_empty: bool,
}

impl Local {
    pub(super) fn archive_blocks_registration(&self, sid: &str) -> bool {
        self.archives.contains_key(sid) || self.archive_preparing(sid)
    }

    pub(super) fn archive_preparing(&self, sid: &str) -> bool {
        self.archive_registrations.contains_key(sid)
            || self.archive_freezing.contains_key(sid)
            || self.archive_quarantine.contains(sid)
    }

    fn revoke_archive_registrations(&mut self, sid: &str) {
        for check in self.checking.values_mut() {
            if check.target == sid || check.source.as_deref() == Some(sid) {
                check.revoked = true;
            }
        }
    }

    pub(super) fn revoke_archive_work(&mut self, sid: &str, through: i64) {
        for (scope, flag) in &self.queued {
            if scope.source == sid
                && let Some(flag) = flag.upgrade()
            {
                flag.store(true, Ordering::Release);
            }
        }
        self.queued.retain(|scope, _| scope.source != sid);
        self.revoke_archive_registrations(sid);
        for (&id, attempt) in &self.in_flight {
            if id <= through && (attempt.target == sid || attempt.source.as_deref() == Some(sid)) {
                attempt.cancel.cancel();
            }
        }
    }
}

pub(crate) struct ArchivePreparation<'a> {
    service: &'a WakeService,
    sid: &'a str,
    operation: Uuid,
    retained: bool,
}

impl ArchivePreparation<'_> {
    pub(crate) fn operation(&self) -> Uuid {
        self.operation
    }

    pub(crate) fn retain(mut self) {
        self.retained = true;
    }
}

impl Drop for ArchivePreparation<'_> {
    fn drop(&mut self) {
        if !self.retained {
            self.service
                .clear_archive_preparation(self.sid, self.operation);
        }
    }
}

impl WakeService {
    pub(crate) async fn reserve_archive_preparation<'a>(
        &'a self,
        sid: &'a str,
        cancel: &CancellationToken,
    ) -> Result<ArchivePreparation<'a>> {
        let operation = Uuid::new_v4();
        let _operation = self.operation(&[Resource::Session(sid)], cancel).await?;
        if self.store.writer.readiness() == Some(false) {
            return Err(super::unavailable(
                "wing.db unavailable before archive preparation",
            ));
        }
        let mut local = self.local();
        if local.archives.contains_key(sid) || local.archive_preparing(sid) {
            return Err(archive_conflict());
        }
        reserve_preparation(&mut local, sid, false)?;
        local.archive_freezing.insert(
            sid.to_owned(),
            FreezeAttempt {
                operation,
                known_empty: true,
            },
        );
        Ok(ArchivePreparation {
            service: self,
            sid,
            operation,
            retained: false,
        })
    }

    pub(crate) fn clear_archive_preparation(&self, sid: &str, operation: Uuid) {
        let mut local = self.local();
        if local
            .archive_freezing
            .get(sid)
            .is_some_and(|attempt| attempt.operation == operation && attempt.known_empty)
        {
            local.archive_freezing.remove(sid);
            self.timers_changed.notify_one();
            self.activity.advance();
        }
    }

    pub(crate) async fn quarantine_archive(&self, sid: &str) -> Result<()> {
        let _operation = self
            .operation(&[Resource::Session(sid)], &CancellationToken::new())
            .await?;
        let mut local = self.local();
        if local.archive_quarantine.len() >= LOSS_LIMIT && !local.archive_quarantine.contains(sid) {
            return Err(freeze_capacity());
        }
        local.archive_quarantine.insert(sid.to_owned());
        local.revoke_archive_registrations(sid);
        self.timers_changed.notify_one();
        self.activity.advance();
        Ok(())
    }

    pub(crate) fn release_archive_quarantine(&self, sid: &str) {
        if self.local().archive_quarantine.remove(sid) {
            self.timers_changed.notify_one();
            self.activity.advance();
        }
    }

    pub(crate) async fn verify_legacy_archive_idle(
        &self,
        sid: &str,
        cancel: &CancellationToken,
    ) -> Result<()> {
        let _operation = self.operation(&[Resource::Session(sid)], cancel).await?;
        if self
            .local()
            .in_flight
            .values()
            .any(|claim| claim.target == sid || claim.source.as_deref() == Some(sid))
            || !self.store.legacy_archive_idle(sid, cancel).await?
        {
            return Err(GatewayError::new(
                ErrorKind::WriteUncertain,
                "legacy archive retains unverified Wake obligations",
            ));
        }
        Ok(())
    }

    /// Returns a boundary over committed Wake registration IDs.
    /// The move owner retains it with the operation and guards later admission for that SID.
    pub async fn archive_wake_cutoff(&self, cancel: &CancellationToken) -> Result<i64> {
        self.store.archive_wake_cutoff(cancel).await
    }

    /// Freezes Wake admission before S3 settles an S2 archive ticket.
    pub async fn prepare_archive_move(
        &self,
        receipt: &MoveReceipt,
        cancel: &CancellationToken,
    ) -> Result<i64> {
        require_archive_direction(receipt)?;
        self.freeze_archive_registrations(receipt.id(), receipt.operation(), cancel)
            .await
    }

    /// Replays Wake cleanup after S3 confirms the physical move with S2.
    pub async fn replay_archive_move(
        &self,
        receipt: &MoveReceipt,
        cancel: &CancellationToken,
    ) -> Result<usize> {
        require_archive_direction(receipt)?;
        let through = self
            .archive_operation_cutoff(receipt.id(), receipt.operation(), cancel)
            .await?
            .ok_or_else(|| not_found("verified archive lacks its original Wake freeze"))?;
        self.replay_verified_archive(receipt.id(), receipt.operation(), through)
            .await
    }

    /// Binds this cutoff durably to S2's prepared operation before S3 may move the directory.
    /// An already-admitted delivery must settle before either endpoint can be frozen.
    pub async fn freeze_archive_registrations(
        &self,
        sid: &str,
        operation: Uuid,
        cancel: &CancellationToken,
    ) -> Result<i64> {
        validate_archive_identity(sid, operation, 0)?;
        let _operation = self.operation(&[Resource::Session(sid)], cancel).await?;
        let prior = {
            let mut local = self.local();
            if let Some(&(owner, through)) = local.archive_registrations.get(sid) {
                return if owner == operation {
                    Ok(through)
                } else {
                    Err(archive_conflict())
                };
            }
            if local.archives.contains_key(sid)
                || local
                    .archive_registrations
                    .values()
                    .any(|&(owner, _)| owner == operation)
                || local.archive_freezing.iter().any(|(other, attempt)| {
                    (other == sid || attempt.operation == operation)
                        && (other != sid || attempt.operation != operation)
                })
            {
                return Err(archive_conflict());
            }
            let prior = local.archive_freezing.get(sid).copied();
            reserve_preparation(&mut local, sid, prior.is_some())?;
            local.archive_freezing.insert(
                sid.to_owned(),
                FreezeAttempt {
                    operation,
                    known_empty: false,
                },
            );
            prior
        };
        let archive = ArchiveCancellation::new(sid, operation);
        let mut known_empty = false;
        let result = match self.store.freeze_archive(&archive).await {
            Err(error) => {
                self.metrics.write_lost();
                if error.kind != ErrorKind::WriteUncertain
                    && prior.is_some_and(|attempt| attempt.known_empty)
                {
                    known_empty = true;
                    Err(error)
                } else {
                    match self
                        .store
                        .lookup_archive_freeze(&archive, &CancellationToken::new())
                        .await
                    {
                        Ok(ArchiveFreeze::Missing) => {
                            known_empty = true;
                            Err(error)
                        }
                        Ok(ArchiveFreeze::Prepared(through)) => {
                            Ok(ArchiveFreeze::Prepared(through))
                        }
                        Ok(_) => Err(archive_conflict()),
                        Err(check) => {
                            tracing::warn!(session_id = sid, %operation, ?check, "Wake archive freeze remains isolated after unknown write");
                            Err(GatewayError {
                                kind: ErrorKind::WriteUncertain,
                                detail: "Wake archive freeze could not be confirmed".into(),
                                source: Some(error.into()),
                            })
                        }
                    }
                }
            }
            result => result,
        };
        let mut local = self.local();
        match result {
            Ok(ArchiveFreeze::Prepared(through)) => {
                local.archive_freezing.remove(sid);
                local
                    .archive_registrations
                    .insert(sid.to_owned(), (operation, through));
            }
            _ if known_empty || matches!(result, Ok(ArchiveFreeze::Full)) => {
                if prior.is_none() {
                    local.archive_freezing.remove(sid);
                } else if let Some(attempt) = local.archive_freezing.get_mut(sid) {
                    attempt.known_empty = true;
                }
            }
            Ok(_) if prior.is_none() => {
                local.archive_freezing.remove(sid);
            }
            _ => {}
        }
        drop(local);
        self.timers_changed.notify_one();
        self.activity.advance();
        match result? {
            ArchiveFreeze::Prepared(through) => Ok(through),
            ArchiveFreeze::Full => Err(freeze_capacity()),
            _ => Err(archive_conflict()),
        }
    }

    /// Reads the exact durable freeze or completed cutoff, including after a lost move ACK.
    pub async fn archive_operation_cutoff(
        &self,
        sid: &str,
        operation: Uuid,
        cancel: &CancellationToken,
    ) -> Result<Option<i64>> {
        validate_archive_identity(sid, operation, 0)?;
        let _operation = self.operation(&[Resource::Session(sid)], cancel).await?;
        let archive = ArchiveCancellation::new(sid, operation);
        let pending = self.local().archive_freezing.get(sid).copied();
        let result = if pending
            .is_some_and(|attempt| attempt.operation == operation && !attempt.known_empty)
        {
            self.store.lookup_archive_freeze(&archive, cancel).await?
        } else {
            self.store.archive_replay_cutoff(&archive, cancel).await?
        };
        match result {
            ArchiveFreeze::Prepared(through) | ArchiveFreeze::Completed(through) => {
                Ok(Some(through))
            }
            ArchiveFreeze::Missing => Ok(None),
            _ => Err(archive_conflict()),
        }
    }

    /// `None` proves the exact operation has no Wake write to undo. An error preserves isolation.
    pub(crate) async fn rollback_archive_cutoff(
        &self,
        receipt: &MoveReceipt,
        cancel: &CancellationToken,
    ) -> Result<Option<i64>> {
        require_archive_direction(receipt)?;
        let sid = receipt.id();
        let operation = receipt.operation();
        let _operation = self.operation(&[Resource::Session(sid)], cancel).await?;
        if self
            .local()
            .archive_freezing
            .get(sid)
            .is_some_and(|attempt| attempt.operation == operation && attempt.known_empty)
        {
            return Ok(None);
        }
        let archive = ArchiveCancellation::new(sid, operation);
        match self.store.rollback_archive_cutoff(&archive, cancel).await? {
            ArchiveFreeze::Prepared(through) | ArchiveFreeze::Released(through) => {
                Ok(Some(through))
            }
            ArchiveFreeze::Missing => {
                if let Some(attempt) = self.local().archive_freezing.get_mut(sid)
                    && attempt.operation == operation
                {
                    attempt.known_empty = true;
                }
                Ok(None)
            }
            _ => Err(archive_conflict()),
        }
    }

    /// Releases this exact freeze only after the move owner verifies S2 canceled the move.
    pub async fn release_rolled_back_archive(
        &self,
        sid: &str,
        operation: Uuid,
        through: i64,
    ) -> Result<()> {
        validate_archive_identity(sid, operation, through)?;
        let _operation = self
            .operation(&[Resource::Session(sid)], &CancellationToken::new())
            .await?;
        if self.local().archives.contains_key(sid) {
            return Err(archive_conflict());
        }
        let archive = ArchiveCancellation::new(sid, operation);
        let released = match self.store.release_archive_freeze(&archive, through).await {
            Err(error) if error.kind == ErrorKind::WriteUncertain => {
                self.metrics.write_lost();
                if self
                    .store
                    .lookup_archive_freeze(&archive, &CancellationToken::new())
                    .await?
                    != ArchiveFreeze::Released(through)
                {
                    return Err(error);
                }
                true
            }
            result => result.inspect_err(|_| self.metrics.write_lost())?,
        };
        if !released {
            return Err(archive_conflict());
        }
        let mut local = self.local();
        if local.archive_registrations.get(sid) == Some(&(operation, through)) {
            local.archive_registrations.remove(sid);
        }
        if local
            .archive_freezing
            .get(sid)
            .is_some_and(|attempt| attempt.operation == operation)
        {
            local.archive_freezing.remove(sid);
        }
        drop(local);
        self.timers_changed.notify_one();
        self.activity.advance();
        Ok(())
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
        validate_archive_identity(sid, operation, through)?;
        let _operation = self
            .operation(&[Resource::Session(sid)], &CancellationToken::new())
            .await?;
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
        if self
            .local()
            .archive_registrations
            .iter()
            .any(|(owner, &(op, cutoff))| {
                (owner == sid || op == operation)
                    && (owner != sid || op != operation || cutoff != through)
            })
        {
            return Err(archive_conflict());
        }
        {
            let mut local = self.local();
            let confirming_freeze = local
                .archive_freezing
                .get(sid)
                .is_some_and(|attempt| attempt.operation == operation)
                && matches!(
                    existing,
                    VerifiedArchive::Prepared | VerifiedArchive::Pending
                );
            if !confirming_freeze
                && local
                    .archive_freezing
                    .iter()
                    .any(|(owner, attempt)| owner == sid || attempt.operation == operation)
            {
                return Err(super::unavailable(
                    "archive Wake freeze write still requires confirmation",
                ));
            }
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
            if confirming_freeze {
                local.archive_freezing.remove(sid);
                local
                    .archive_registrations
                    .insert(sid.to_owned(), (operation, through));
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
        if matches!(
            existing,
            VerifiedArchive::Missing | VerifiedArchive::Prepared
        ) {
            let stored = match self.store.remember_verified_archive(archive, through).await {
                Err(error) if error.kind == ErrorKind::WriteUncertain => {
                    self.metrics.write_lost();
                    match self.store.verified_archive(archive, through).await? {
                        VerifiedArchive::Missing | VerifiedArchive::Prepared => return Err(error),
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

fn reserve_preparation(local: &mut Local, sid: &str, reserved: bool) -> Result<()> {
    if local.disabled || local.startup_disabled || (local.dispatch_quiescing && !reserved) {
        return Err(super::unavailable(
            "cannot prepare archive during Wake shutdown or degradation",
        ));
    }
    if !reserved && local.archive_registrations.len() + local.archive_freezing.len() >= LOSS_LIMIT {
        return Err(freeze_capacity());
    }
    if local
        .in_flight
        .values()
        .any(|claim| claim.target == sid || claim.source.as_deref() == Some(sid))
    {
        return Err(super::unavailable(
            "archive wake delivery is still settling",
        ));
    }
    local.revoke_archive_registrations(sid);
    Ok(())
}

fn require_archive_direction(receipt: &MoveReceipt) -> Result<()> {
    if receipt.direction() != MoveDirection::Archive {
        return Err(invalid(
            "Wake archive operation requires an archive move ticket",
        ));
    }
    Ok(())
}

fn validate_archive_identity(sid: &str, operation: Uuid, through: i64) -> Result<()> {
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
    Ok(())
}

fn freeze_capacity() -> GatewayError {
    GatewayError::new(
        ErrorKind::Overloaded,
        "archive registration freeze capacity exceeded",
    )
}

fn archive_conflict() -> GatewayError {
    GatewayError::new(
        ErrorKind::Conflict,
        "archive Wake receipt does not match the scope or operation",
    )
}
