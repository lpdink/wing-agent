use super::*;
use crate::boundary::storage::HistoryCheckpoint;
use crate::storage::{
    SessionBackend, open,
    tests::{SyncAction, SyncFile, fixture},
};
use futures_util::TryStreamExt;
use serde_json::json;

fn record(id: &str) -> Document {
    json!({"uuid":id,"role":"user","content":id})
        .as_object()
        .unwrap()
        .clone()
}

#[tokio::test]
async fn explicit_ticket_outcomes_cover_success_cancel_stale_and_memory() {
    let (_root, paths, storage, token) = fixture().await;
    for (backend, store) in [
        (SessionBackend::File, &storage.file),
        (SessionBackend::Memory, &storage.memory),
    ] {
        let sid = if backend == SessionBackend::File {
            "file-session"
        } else {
            "memory-session"
        };
        let child = store.claim(sid, &token).await.unwrap();
        store
            .save_metadata(&child, record("metadata"), &token)
            .await
            .unwrap();
        let writer = storage
            .tracked_history(backend, &child, &token)
            .await
            .unwrap();
        assert!(writer.prepare(vec![]).is_err());
        assert!(writer.prepare(vec![record("dup"), record("dup")]).is_err());
        assert!(writer.prepare(vec![Document::new()]).is_err());
        let cancelled = CancellationToken::new();
        cancelled.cancel();
        let attempt = writer.prepare(vec![record("a")]).unwrap();
        let ticket = attempt.ticket();
        assert_eq!(
            storage
                .verify_append(backend, &child, &ticket, &token)
                .await
                .unwrap(),
            AppendOutcome::Uncertain
        );
        assert_eq!(
            attempt.commit(&cancelled).await.unwrap_err().kind,
            ErrorKind::Cancelled
        );
        assert_eq!(
            storage
                .verify_append(backend, &child, &ticket, &token)
                .await
                .unwrap(),
            AppendOutcome::RolledBack
        );
        let attempt = writer
            .prepare(vec![record("second"), record("third")])
            .unwrap();
        let ticket = attempt.ticket();
        attempt.commit(&token).await.unwrap();
        assert_eq!(
            storage
                .verify_append(backend, &child, &ticket, &token)
                .await
                .unwrap(),
            AppendOutcome::Committed
        );
        assert!(
            storage
                .pending_append(backend, &child, &token)
                .await
                .unwrap()
                .is_none()
        );
        let rows: Vec<_> = writer
            .history
            .records(token.clone())
            .await
            .unwrap()
            .try_collect()
            .await
            .unwrap();
        assert_eq!(rows, [record("second"), record("third")]);
        assert_eq!(
            storage
                .recover_append(
                    backend,
                    &child,
                    ticket.candidate(),
                    AppendRecovery::Confirm,
                    &token
                )
                .await
                .unwrap(),
            AppendOutcome::Uncertain
        );
        let other = if backend == SessionBackend::Memory {
            SessionBackend::File
        } else {
            SessionBackend::Memory
        };
        assert_eq!(
            storage
                .verify_append(other, &child, &ticket, &token)
                .await
                .unwrap(),
            AppendOutcome::Uncertain
        );
        let attempt = writer.prepare(vec![record("blocked-by-seal")]).unwrap();
        let sealed = attempt.ticket();
        writer.history.seal().await.unwrap();
        assert_eq!(
            attempt.commit(&token).await.unwrap_err().kind,
            ErrorKind::Conflict
        );
        assert_eq!(
            storage
                .verify_append(backend, &child, &sealed, &token)
                .await
                .unwrap(),
            AppendOutcome::RolledBack
        );
        if backend == SessionBackend::File {
            storage.file.archive(sid, &token).await.unwrap();
            assert_eq!(
                storage
                    .verify_append(backend, &child, &ticket, &token)
                    .await
                    .unwrap(),
                AppendOutcome::Uncertain
            );
            storage.file.restore(sid, &token).await.unwrap();
        }
    }
    assert!(!paths.sessions.join("sessions/owner_inbox.json").exists());
    assert!(!paths.sessions.join("sessions").join(INTENT).exists());
    storage.shutdown.shutdown().await.unwrap();
}

#[tokio::test]
async fn physical_faults_recover_with_exact_candidate_or_explicit_tail_rollback() {
    let (_root, paths, storage, token) = fixture().await;
    let backend = SessionBackend::File;
    for (sid, expected) in [
        ("rollback", AppendOutcome::RolledBack),
        ("complete", AppendOutcome::Committed),
        ("unconfirmed-complete", AppendOutcome::RolledBack),
        ("partial", AppendOutcome::RolledBack),
    ] {
        let child = storage.file.claim(sid, &token).await.unwrap();
        let writer = storage
            .tracked_history(backend, &child, &token)
            .await
            .unwrap();
        writer
            .history
            .append(vec![record("anchor")], &token)
            .await
            .unwrap();
        let attempt = writer.prepare(vec![record("a"), record("b")]).unwrap();
        let candidate = attempt.ticket().candidate().clone();
        let original = fs::read(paths.sessions.join(sid).join(disk::HISTORY)).unwrap();
        let path = paths.sessions.join(sid);
        let scope = candidate.clone();
        let original_size = original.len() as u64;
        let errors = writer
            .log
            .cap
            .run(&token, true, move |state, _| {
                let payload = disk::encode_history(&[record("a"), record("b")])?;
                let history = path.join(disk::HISTORY);
                let mut file = disk::regular(&history, true)?.unwrap();
                let proof = Proof::new(scope, &mut file, &payload)?;
                let mut file = SyncFile::open(
                    history.clone(),
                    vec![SyncAction::Failure, SyncAction::Failure],
                );
                file.fail_truncate = sid != "rollback";
                let result = write_marked(state, &path, &mut file, proof, &payload);
                assert_eq!(result.unwrap_err().kind, ErrorKind::WriteUncertain);
                if sid == "partial" {
                    disk::regular(&history, true)?
                        .unwrap()
                        .set_len(original_size + (payload.len() as u64 / 2))
                        .unwrap();
                }
                Ok(())
            })
            .await;
        errors.unwrap();
        assert_eq!(
            storage
                .pending_append(backend, &child, &token)
                .await
                .unwrap(),
            Some(candidate.clone())
        );
        assert_eq!(
            writer
                .history
                .append(vec![record("never")], &token)
                .await
                .unwrap_err()
                .kind,
            ErrorKind::WriteUncertain
        );
        assert_eq!(
            storage.file.archive(sid, &token).await.unwrap_err().kind,
            ErrorKind::WriteUncertain
        );
        let rows: Vec<_> = writer
            .history
            .records(token.clone())
            .await
            .unwrap()
            .try_collect()
            .await
            .unwrap();
        assert_eq!(rows, [record("anchor")]);
        let mut reader = storage
            .history
            .open_reader(sid, &token)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(reader.version().upper, Some(original_size));
        reader.resume(HistoryCheckpoint {
            offset: 0,
            prefix: None,
            version: None,
            lineage: None,
        });
        assert_eq!(reader.read(1024, 10, &token).await.unwrap().lines.len(), 1);
        let mut wrong = candidate.clone();
        wrong.uuids.reverse();
        assert_eq!(
            storage
                .recover_append(backend, &child, &wrong, AppendRecovery::RollBack, &token)
                .await
                .unwrap(),
            AppendOutcome::Uncertain
        );
        let action = if sid == "unconfirmed-complete" {
            AppendRecovery::RollBack
        } else {
            AppendRecovery::Confirm
        };
        let outcome = storage
            .recover_append(backend, &child, &candidate, action, &token)
            .await
            .unwrap();
        if sid == "partial" {
            assert_eq!(outcome, AppendOutcome::Uncertain);
            assert_eq!(
                storage
                    .recover_append(
                        backend,
                        &child,
                        &candidate,
                        AppendRecovery::RollBack,
                        &token
                    )
                    .await
                    .unwrap(),
                expected
            );
        } else {
            assert_eq!(outcome, expected);
        }
        let rows: Vec<_> = writer
            .history
            .records(token.clone())
            .await
            .unwrap()
            .try_collect()
            .await
            .unwrap();
        assert_eq!(
            rows.len(),
            if expected == AppendOutcome::Committed {
                3
            } else {
                1
            }
        );
        assert!(!paths.sessions.join(sid).join(INTENT).exists());
    }
    storage.shutdown.shutdown().await.unwrap();
}

#[tokio::test]
async fn persisted_intent_fences_cold_reopen_and_malformed_evidence_stays_fenced() {
    let (_root, paths, storage, token) = fixture().await;
    let sid = "reopened";
    let backend = SessionBackend::File;
    let original = storage.file.claim(sid, &token).await.unwrap();
    let writer = storage
        .tracked_history(backend, &original, &token)
        .await
        .unwrap();
    let attempt = writer.prepare(vec![record("unit")]).unwrap();
    let ticket = attempt.ticket();
    let payload = disk::encode_history(&[record("unit")]).unwrap();
    let path = paths.sessions.join(sid);
    let mut file = disk::regular(&path.join(disk::HISTORY), true)
        .unwrap()
        .unwrap();
    let proof = Proof::new(ticket.candidate().clone(), &mut file, &payload).unwrap();
    install_proof(&path, &proof).unwrap();
    use std::io::Write;
    file.write_all(&payload).unwrap();
    file.sync_all().unwrap();
    drop(file);
    storage.shutdown.shutdown().await.unwrap();
    let reopened = open(paths, CancellationToken::new()).await.unwrap();
    let new = reopened.file.resolve(sid, &token).await.unwrap().unwrap();
    assert_ne!(original.generation, new.generation);
    assert_eq!(
        reopened
            .verify_append(backend, &new, &ticket, &token)
            .await
            .unwrap(),
        AppendOutcome::Uncertain
    );
    let log = reopened.file.open_log(&new, &token).await.unwrap();
    assert!(
        log.records(token.clone())
            .await
            .unwrap()
            .try_next()
            .await
            .unwrap()
            .is_none()
    );
    let pending = reopened
        .pending_append(backend, &new, &token)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(pending, proof.candidate);
    for action in [AppendRecovery::Confirm, AppendRecovery::RollBack] {
        assert_eq!(
            reopened
                .recover_append(backend, &new, &pending, action, &token)
                .await
                .unwrap(),
            AppendOutcome::Committed
        );
    }
    assert_eq!(
        log.records(token.clone())
            .await
            .unwrap()
            .try_next()
            .await
            .unwrap(),
        Some(record("unit").into())
    );
    fs::write(path.join(INTENT), b"bad intent").unwrap();
    assert_eq!(
        reopened
            .pending_append(backend, &new, &token)
            .await
            .err()
            .unwrap()
            .kind,
        ErrorKind::WriteUncertain
    );
    assert_eq!(
        log.records(token.clone()).await.err().unwrap().kind,
        ErrorKind::WriteUncertain
    );
    assert_eq!(
        log.append(vec![record("never")], &token)
            .await
            .unwrap_err()
            .kind,
        ErrorKind::WriteUncertain
    );
    reopened.shutdown.shutdown().await.unwrap();
}

#[tokio::test(flavor = "current_thread")]
async fn dropping_receivers_preserves_started_commit_and_cancels_unstarted_attempt() {
    use std::{sync::mpsc, time::Duration};
    let (_root, paths, storage, token) = fixture().await;
    let backend = SessionBackend::File;
    let session = storage.file.claim("paused", &token).await.unwrap();
    let writer = storage
        .tracked_history(backend, &session, &token)
        .await
        .unwrap();
    writer
        .history
        .append(vec![record("initial")], &token)
        .await
        .unwrap();
    let attempt = writer.prepare(vec![record("started")]).unwrap();
    let committed = attempt.ticket();
    let request = token.child_token();
    let (entered, syncing) = tokio::sync::oneshot::channel();
    let (release, paused) = mpsc::channel();
    let path = paths.sessions.join("paused").join(disk::HISTORY);
    let caller = tokio::spawn(async move {
        attempt
            .commit_with(&request, move |state, directory, _file, proof, payload| {
                let mut file = SyncFile::open(path, vec![SyncAction::Wait(entered, paused)]);
                write_marked(state, directory, &mut file, proof, payload)
            })
            .await
    });
    tokio::time::timeout(Duration::from_secs(2), syncing)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(committed.outcome(), AppendOutcome::Uncertain);
    let unstarted = writer.prepare(vec![record("unstarted")]).unwrap();
    let absent = unstarted.ticket();
    let mut waiting = Box::pin(unstarted.commit(&token));
    assert!(futures_util::poll!(&mut waiting).is_pending());
    drop(waiting);
    caller.abort();
    let _ = caller.await;
    tokio::time::timeout(Duration::from_secs(2), async {
        let fork = storage
            .begin_fork(backend, "unrelated", &token)
            .await
            .unwrap();
        fork.save_metadata(record("meta"), &token).await.unwrap();
        fork.publish(&token).await.unwrap();
    })
    .await
    .unwrap();
    release.send(()).unwrap();
    assert_eq!(
        storage
            .verify_append(backend, &session, &committed, &token)
            .await
            .unwrap(),
        AppendOutcome::Committed
    );
    assert_eq!(
        storage
            .verify_append(backend, &session, &absent, &token)
            .await
            .unwrap(),
        AppendOutcome::RolledBack
    );
    let rows: Vec<_> = writer
        .history
        .records(token.clone())
        .await
        .unwrap()
        .try_collect()
        .await
        .unwrap();
    assert_eq!(rows, [record("initial"), record("started")]);
    storage.shutdown.shutdown().await.unwrap();
}

#[tokio::test]
async fn recovery_ack_survives_waiter_drop_and_a_second_recovery() {
    use std::{sync::mpsc, time::Duration};
    let (_root, paths, storage, token) = fixture().await;
    let backend = SessionBackend::File;
    let session = storage.file.claim("ack", &token).await.unwrap();
    let log = storage
        .tracked_history(backend, &session, &token)
        .await
        .unwrap();
    log.history
        .append(vec![record("base")], &token)
        .await
        .unwrap();
    let dir = paths.sessions.join("ack");
    let first = log.prepare(vec![record("first")]).unwrap();
    let first_ticket = first.ticket();
    let first_dir = dir.clone();
    first
        .commit_with(&token, move |state, _, _, proof, bytes| {
            let mut file = SyncFile::open(first_dir.join(disk::HISTORY), vec![SyncAction::Failure]);
            file.fail_truncate = true;
            write_marked(state, &first_dir, &mut file, proof, bytes)
        })
        .await
        .unwrap_err();
    let pending = storage
        .pending_append(backend, &session, &token)
        .await
        .unwrap()
        .unwrap();
    let (settled, reached) = tokio::sync::oneshot::channel();
    let (release, paused) = mpsc::channel();
    let pending_in_job = pending.clone();
    let scope = log.log.cap.clone();
    let request = token.clone();
    let generation = session.generation;
    let caller = tokio::spawn(async move {
        scope
            .run(&request, true, move |state, path| {
                let outcome = recover(
                    state,
                    path.unwrap(),
                    pending_in_job,
                    generation,
                    AppendRecovery::RollBack,
                )?;
                settled.send(()).unwrap();
                paused.recv_timeout(Duration::from_secs(5)).unwrap();
                Ok(outcome)
            })
            .await
    });
    reached.await.unwrap();
    caller.abort();
    let _ = caller.await;
    release.send(()).unwrap();
    assert_eq!(
        storage
            .recover_append(backend, &session, &pending, AppendRecovery::Confirm, &token)
            .await
            .unwrap(),
        AppendOutcome::RolledBack
    );

    let second = log.prepare(vec![record("second")]).unwrap();
    let second_ticket = second.ticket();
    second
        .commit_with(&token, move |state, _, _, proof, bytes| {
            let mut file = SyncFile::open(dir.join(disk::HISTORY), vec![SyncAction::Failure]);
            file.fail_truncate = true;
            write_marked(state, &dir, &mut file, proof, bytes)
        })
        .await
        .unwrap_err();
    assert_eq!(
        storage
            .recover_append(
                backend,
                &session,
                second_ticket.candidate(),
                AppendRecovery::Confirm,
                &token
            )
            .await
            .unwrap(),
        AppendOutcome::Committed
    );
    assert_eq!(
        storage
            .verify_append(backend, &session, &first_ticket, &token)
            .await
            .unwrap(),
        AppendOutcome::RolledBack
    );
    assert_eq!(
        storage
            .recover_append(
                backend,
                &session,
                &pending,
                AppendRecovery::RollBack,
                &token
            )
            .await
            .unwrap(),
        AppendOutcome::RolledBack
    );
    storage.shutdown.shutdown().await.unwrap();
}

#[tokio::test]
async fn cold_short_foreign_tail_and_legacy_writer_remain_fenced() {
    use std::io::Write;
    let (_root, paths, storage, token) = fixture().await;
    let backend = SessionBackend::File;
    let session = storage.file.claim("foreign", &token).await.unwrap();
    let log = storage
        .tracked_history(backend, &session, &token)
        .await
        .unwrap();
    log.history
        .append(vec![record("base")], &token)
        .await
        .unwrap();
    let candidate = vec![record(&"x".repeat(120))];
    let dir = paths.sessions.join("foreign");
    let history = dir.join(disk::HISTORY);
    let base = fs::read(&history).unwrap().len() as u64;
    let scope = dir.clone();
    log.log
        .cap
        .run(&token, true, move |state, _| {
            let bytes = disk::encode_history(&candidate)?;
            let path = scope.join(disk::HISTORY);
            let mut file = disk::regular(&path, true)?.unwrap();
            write_live_with(
                state,
                &scope,
                &candidate,
                &bytes,
                &mut file,
                |state, path, _, proof, bytes| {
                    let mut file =
                        SyncFile::open(path.join(disk::HISTORY), vec![SyncAction::Failure]);
                    file.fail_truncate = true;
                    write_marked(state, path, &mut file, proof, bytes)
                },
            )
        })
        .await
        .unwrap_err();
    let pending = storage
        .pending_append(backend, &session, &token)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(pending.uuids(), ["x".repeat(120)]);
    let mut file = disk::regular(&history, true).unwrap().unwrap();
    file.set_len(base + 8).unwrap();
    file.write_all(&disk::encode_history(&[record("foreign")]).unwrap())
        .unwrap();
    file.sync_all().unwrap();
    assert_eq!(
        storage
            .recover_append(
                backend,
                &session,
                &pending,
                AppendRecovery::RollBack,
                &token
            )
            .await
            .unwrap(),
        AppendOutcome::Uncertain
    );
    let bytes = fs::read(&history).unwrap();
    storage.shutdown.shutdown().await.unwrap();
    let cold = open(paths, CancellationToken::new()).await.unwrap();
    let session = cold.file.resolve("foreign", &token).await.unwrap().unwrap();
    let pending = cold
        .pending_append(backend, &session, &token)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        cold.recover_append(
            backend,
            &session,
            &pending,
            AppendRecovery::RollBack,
            &token
        )
        .await
        .unwrap(),
        AppendOutcome::Uncertain
    );
    assert_eq!(fs::read(&history).unwrap(), bytes);
    let writer = cold
        .tracked_history(backend, &session, &token)
        .await
        .unwrap();
    assert_eq!(
        writer
            .prepare(vec![record("new")])
            .unwrap()
            .commit(&token)
            .await
            .unwrap_err()
            .kind,
        ErrorKind::WriteUncertain
    );
    assert_eq!(
        writer
            .history
            .records(token.clone())
            .await
            .unwrap()
            .try_collect::<Vec<_>>()
            .await
            .unwrap(),
        [record("base")]
    );
    cold.shutdown.shutdown().await.unwrap();
}

#[tokio::test]
async fn first_inode_without_intent_is_hidden_until_a_cold_retry_publishes_history() {
    let (_root, paths, storage, token) = fixture().await;
    let id = "20240101-020304-uncommitted";
    storage.file.claim(id, &token).await.unwrap();
    let path = paths.sessions.join(id);
    drop(open_history(&path).unwrap());
    assert!(!path.join(INTENT).exists());
    storage.shutdown.shutdown().await.unwrap();
    let storage = open(paths.clone(), CancellationToken::new()).await.unwrap();
    assert!(storage.file.resolve(id, &token).await.unwrap().is_none());
    assert!(
        storage
            .file
            .summaries(StorageArea::Live, token.clone())
            .await
            .unwrap()
            .try_next()
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        !storage
            .presence(SessionBackend::File, id, &token)
            .await
            .unwrap()
            .archivable
    );
    storage.file.archive(id, &token).await.unwrap();
    assert!(path.is_dir());
    let before = storage
        .history
        .directory_version(StorageArea::Live, &token)
        .await
        .unwrap();
    let entry = storage.file.claim(id, &token).await.unwrap();
    storage
        .file
        .open_log(&entry, &token)
        .await
        .unwrap()
        .append(vec![record("retry")], &token)
        .await
        .unwrap();
    assert_ne!(
        storage
            .history
            .directory_version(StorageArea::Live, &token)
            .await
            .unwrap(),
        before
    );
    assert_eq!(
        storage.file.resolve(id, &token).await.unwrap().unwrap().id,
        id
    );
    assert!(
        storage
            .file
            .summaries(StorageArea::Live, token.clone())
            .await
            .unwrap()
            .try_next()
            .await
            .unwrap()
            .is_some()
    );
    storage.shutdown.shutdown().await.unwrap();
}

#[tokio::test]
async fn large_append_proof_reopens_and_confirms_every_uuid() {
    let (_root, paths, storage, cancel) = fixture().await;
    let backend = SessionBackend::File;
    let session = storage.file.claim("many-uuids", &cancel).await.unwrap();
    let tracked = storage
        .tracked_history(backend, &session, &cancel)
        .await
        .unwrap();
    tracked
        .history
        .append(vec![record("baseline")], &cancel)
        .await
        .unwrap();
    let batch: Vec<_> = (0..8300)
        .map(|index| {
            let mut row = record("payload");
            row.insert("uuid".into(), format!("{index:0129}").into());
            row
        })
        .collect();
    let attempt = tracked.prepare(batch.clone()).unwrap();
    let result = attempt
        .commit_with(&cancel, |state, path, file, proof, payload| {
            install_proof(path, &proof)?;
            disk::append(file, payload, &mut state.confirmed)?;
            state.intent = Some(proof);
            Err(fenced("interrupted before append confirmation"))
        })
        .await;
    assert_eq!(result.unwrap_err().kind, ErrorKind::WriteUncertain);
    assert!(
        std::fs::metadata(paths.sessions.join("many-uuids").join(INTENT))
            .unwrap()
            .len()
            > 1024 * 1024
    );
    storage.shutdown.shutdown().await.unwrap();

    let cancel = CancellationToken::new();
    let cold = crate::storage::open(paths, cancel.clone()).await.unwrap();
    let session = cold
        .file
        .resolve("many-uuids", &cancel)
        .await
        .unwrap()
        .unwrap();
    let candidate = cold
        .pending_append(backend, &session, &cancel)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(candidate.uuids.len(), batch.len());
    assert_eq!(
        cold.recover_append(
            backend,
            &session,
            &candidate,
            AppendRecovery::Confirm,
            &cancel
        )
        .await
        .unwrap(),
        AppendOutcome::Committed
    );
    let log = cold.file.open_log(&session, &cancel).await.unwrap();
    let rows = log
        .records(cancel.clone())
        .await
        .unwrap()
        .try_collect::<Vec<_>>()
        .await
        .unwrap();
    assert_eq!(rows[0], record("baseline"));
    assert_eq!(rows[1..], batch);
    assert!(
        cold.pending_append(backend, &session, &cancel)
            .await
            .unwrap()
            .is_none()
    );
    cold.shutdown.shutdown().await.unwrap();
}
