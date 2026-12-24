use std::{fs, io};

use futures_util::TryStreamExt;
use serde_json::json;

use super::*;
use crate::boundary::ErrorKind;
use crate::storage::{SessionBackend, open, tests::fixture};

fn meta() -> crate::boundary::Document {
    serde_json::from_value(
        json!({"session_name":"move", "creation":{"created_at":"2020-01-01T00:00:00"}}),
    )
    .unwrap()
}

#[tokio::test]
async fn move_receipt_settles_both_directions_after_two_sync_failures_and_cold_open() {
    let (_tmp, paths, storage, cancel) = fixture().await;
    let live = storage.file.claim("moving", &cancel).await.unwrap();
    storage
        .file
        .save_metadata(&live, meta(), &cancel)
        .await
        .unwrap();
    let history =
        serde_json::from_value(json!({"uuid":"seed","role":"user","content":"saved"})).unwrap();
    storage
        .file
        .open_log(&live, &cancel)
        .await
        .unwrap()
        .append(vec![history], &cancel)
        .await
        .unwrap();
    let mut storage = storage;
    let mut entry = live;
    let mut completed = None;
    for direction in [MoveDirection::Archive, MoveDirection::Restore] {
        let receipt = storage
            .begin_move(&entry, direction, &cancel)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(receipt.source_generation(), entry.generation);
        assert_eq!(
            storage.pending_move("moving", &cancel).await.unwrap(),
            Some(receipt.clone())
        );
        let owner = storage.file_backend.clone();
        if let Some(previous) = completed {
            assert!(storage.settle_move(&previous, &cancel).await.is_err());
        }
        for name in [".archive", "sessions"] {
            let root = owner.root.clone().unwrap();
            let retry = receipt.clone();
            let store = owner.clone();
            let caller = cancel.clone();
            let error = owner
                .at("moving", &cancel, move |state| {
                    store.settle_disk_with(&retry, state, &caller, |path| {
                        if path == root.join(name) || (name == "sessions" && path == root) {
                            return Err(disk::io(io::Error::other(
                                "injected directory sync failure",
                            )));
                        }
                        disk::sync_directory(path)
                    })
                })
                .await
                .err()
                .unwrap();
            assert_eq!(error.kind, ErrorKind::WriteUncertain);
        }
        let wrong = match direction {
            MoveDirection::Archive => storage.file.restore("moving", &cancel).await,
            MoveDirection::Restore => storage.file.archive("moving", &cancel).await,
        };
        assert_eq!(wrong.unwrap_err().kind, ErrorKind::WriteUncertain);
        assert!(
            storage
                .creations(SessionBackend::File, direction.to(), cancel.clone())
                .await
                .unwrap()
                .try_next()
                .await
                .unwrap()
                .is_none()
        );
        let physical = paths.sessions.join(".archive/index.json");
        assert!(storage.archive_entries(&cancel).await.unwrap().is_empty());
        assert_eq!(physical.exists(), direction == MoveDirection::Restore);
        assert!(
            storage
                .history
                .open_reader("moving", &cancel)
                .await
                .unwrap()
                .is_none()
        );
        let located = storage
            .file
            .resolve("moving", &cancel)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(located.area, direction.to());
        assert!(
            storage
                .summary(SessionBackend::File, &located, &cancel)
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            storage
                .history
                .sessions(direction.to(), cancel.clone())
                .await
                .unwrap()
                .try_next()
                .await
                .unwrap()
                .is_none()
        );
        assert!(owner.lane_count() > 0);
        storage.shutdown.shutdown().await.unwrap();
        storage = open(paths.clone(), CancellationToken::new()).await.unwrap();
        let found = storage
            .pending_moves(cancel.clone())
            .await
            .unwrap()
            .try_collect::<Vec<_>>()
            .await
            .unwrap();
        assert_eq!(found, std::slice::from_ref(&receipt));
        let settled = storage.settle_move(&receipt, &cancel).await.unwrap();
        assert_eq!(settled.session.area, direction.to());
        assert!(settled.index_updated);
        assert_eq!(
            storage
                .settle_move(&receipt, &cancel)
                .await
                .unwrap()
                .session
                .generation,
            settled.session.generation
        );
        assert_eq!(
            storage.pending_move("moving", &cancel).await.unwrap(),
            Some(receipt.clone())
        );
        if direction == MoveDirection::Archive {
            assert_eq!(
                storage.archive_entries(&cancel).await.unwrap()[0].id,
                "moving"
            );
        } else {
            storage
                .file
                .save_metadata(&settled.session, meta(), &cancel)
                .await
                .unwrap();
            assert!(storage.archive_entries(&cancel).await.unwrap().is_empty());
        }
        assert!(storage.acknowledge_move(&receipt, &cancel).await.unwrap());
        assert!(!storage.acknowledge_move(&receipt, &cancel).await.unwrap());
        entry = settled.session;
        completed = Some(receipt);
    }
    storage.shutdown.shutdown().await.unwrap();
}

#[tokio::test]
async fn move_rejects_replaced_directory_and_corrupted_receipt_after_restart() {
    let (_tmp, paths, storage, cancel) = fixture().await;
    let live = storage.file.claim("replace", &cancel).await.unwrap();
    storage
        .file
        .save_metadata(&live, meta(), &cancel)
        .await
        .unwrap();
    let receipt = storage
        .begin_move(&live, MoveDirection::Archive, &cancel)
        .await
        .unwrap()
        .unwrap();
    assert!(paths.sessions.join("replace/metadata.json").exists());
    let aside = paths.sessions.join(".old-original");
    fs::rename(paths.sessions.join("replace"), &aside).unwrap();
    fs::create_dir(paths.sessions.join("replace")).unwrap();
    fs::write(paths.sessions.join("replace/metadata.json"), b"{}").unwrap();
    storage.shutdown.shutdown().await.unwrap();
    let cold = open(paths.clone(), CancellationToken::new()).await.unwrap();
    assert_eq!(
        cold.settle_move(&receipt, &cancel)
            .await
            .err()
            .unwrap()
            .kind,
        ErrorKind::WriteUncertain
    );
    assert_eq!(
        fs::read(paths.sessions.join("replace/metadata.json")).unwrap(),
        b"{}"
    );
    let item = cold
        .file
        .resolve("replace", &cancel)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        cold.file
            .save_metadata(&item, meta(), &cancel)
            .await
            .unwrap_err()
            .kind,
        ErrorKind::WriteUncertain
    );
    let receipt_path = paths.sessions.join(JOURNAL).join("replace");
    fs::write(&receipt_path, b"broken").unwrap();
    assert_eq!(
        cold.pending_move("replace", &cancel)
            .await
            .err()
            .unwrap()
            .kind,
        ErrorKind::WriteUncertain
    );
    assert!(
        cold.pending_moves(cancel.clone())
            .await
            .unwrap()
            .try_next()
            .await
            .is_err()
    );
    assert!(cold.file.claim("independent", &cancel).await.is_ok());
    assert_eq!(fs::read(receipt_path).unwrap(), b"broken");
    cold.shutdown.shutdown().await.unwrap();
}

#[tokio::test]
async fn move_checksum_rejects_parseable_damage_and_torn_confirmation_is_retryable() {
    let (_tmp, paths, storage, cancel) = fixture().await;
    let live = storage.file.claim("integrity", &cancel).await.unwrap();
    storage
        .file
        .save_metadata(&live, meta(), &cancel)
        .await
        .unwrap();
    let receipt = storage
        .begin_move(&live, MoveDirection::Archive, &cancel)
        .await
        .unwrap()
        .unwrap();
    let path = paths.sessions.join(".wing-moves/integrity");
    let mut bytes = fs::read(&path).unwrap();
    let key = b"source_generation\":";
    let digit = bytes
        .windows(key.len())
        .position(|slice| slice == key)
        .unwrap()
        + key.len();
    let original = bytes[digit];
    bytes[digit] = if original == b'9' { b'8' } else { b'9' };
    fs::write(&path, &bytes).unwrap();
    assert_eq!(
        storage
            .pending_move("integrity", &cancel)
            .await
            .unwrap_err()
            .kind,
        ErrorKind::WriteUncertain
    );
    assert_eq!(fs::read(&path).unwrap(), bytes);
    bytes[digit] = original;
    let boundary = bytes.len();
    bytes.extend_from_slice(b"\ncommitt");
    fs::write(&path, &bytes).unwrap();
    storage.shutdown.shutdown().await.unwrap();
    let cold = open(paths, CancellationToken::new()).await.unwrap();
    assert_eq!(
        cold.pending_move("integrity", &cancel).await.unwrap(),
        Some(receipt.clone())
    );
    assert!(
        cold.settle_move(&receipt, &cancel)
            .await
            .unwrap()
            .index_updated
    );
    assert!(fs::read(&path).unwrap()[boundary..].starts_with(b"\ncommitted:"));
    cold.shutdown.shutdown().await.unwrap();
}

#[tokio::test]
async fn missing_archive_index_recovers_an_explicit_time_before_and_after_ack() {
    let (_tmp, paths, storage, cancel) = fixture().await;
    let live = storage.file.claim("explicit-time", &cancel).await.unwrap();
    storage
        .file
        .save_metadata(&live, meta(), &cancel)
        .await
        .unwrap();
    let receipt = storage
        .begin_move(&live, MoveDirection::Archive, &cancel)
        .await
        .unwrap()
        .unwrap();
    let done = storage.settle_move(&receipt, &cancel).await.unwrap();
    assert!(done.index_updated);
    let time = storage.archive_entries(&cancel).await.unwrap()[0]
        .archived_at
        .clone()
        .unwrap();
    let index = paths.sessions.join(".archive/index.json");
    for cleaned in [false, true] {
        if cleaned {
            assert!(storage.acknowledge_move(&receipt, &cancel).await.unwrap());
        }
        fs::remove_file(&index).unwrap();
        assert_eq!(
            storage
                .summary(SessionBackend::File, &done.session, &cancel)
                .await
                .unwrap()
                .unwrap()
                .archived_at
                .as_deref(),
            Some(time.as_str())
        );
        assert_eq!(
            storage.archive_entries(&cancel).await.unwrap()[0]
                .archived_at
                .as_deref(),
            Some(time.as_str())
        );
        assert!(index.is_file());
    }
    storage.shutdown.shutdown().await.unwrap();
}

#[tokio::test]
async fn torn_successor_uses_only_a_physically_verified_predecessor() {
    for installed in [false, true] {
        let (_root, paths, storage, cancel) = fixture().await;
        let entry = storage.file.claim("journal", &cancel).await.unwrap();
        storage
            .file
            .save_metadata(&entry, meta(), &cancel)
            .await
            .unwrap();
        storage.file.archive("journal", &cancel).await.unwrap();
        let previous = storage
            .pending_move("journal", &cancel)
            .await
            .unwrap()
            .unwrap();
        let journal = paths.sessions.join(".wing-moves/journal");
        let committed = fs::read(&journal).unwrap();
        let owner = storage.file_backend.clone();
        let token = cancel.clone();
        owner
            .clone()
            .at("journal", &cancel, move |state| {
                owner.prepare_move(state, "journal", MoveDirection::Restore, None, &token)
            })
            .await
            .unwrap()
            .unwrap();
        let mut prepared = fs::read(&journal).unwrap();
        assert!(prepared.starts_with(&committed));
        assert!(prepared.len() > committed.len() + FRAME_HEADER);
        prepared.truncate(prepared.len() - 2);
        fs::write(&journal, &prepared).unwrap();
        if installed {
            fs::rename(
                paths.sessions.join(".archive/journal"),
                paths.sessions.join("journal"),
            )
            .unwrap();
        }
        storage.shutdown.shutdown().await.unwrap();
        let cold = open(paths, CancellationToken::new()).await.unwrap();
        if installed {
            assert_eq!(
                cold.pending_move("journal", &cancel)
                    .await
                    .unwrap_err()
                    .kind,
                ErrorKind::WriteUncertain
            );
            assert_eq!(fs::read(&journal).unwrap(), prepared);
        } else {
            assert_eq!(
                cold.pending_move("journal", &cancel)
                    .await
                    .unwrap()
                    .unwrap(),
                previous
            );
            cold.file.restore("journal", &cancel).await.unwrap();
            assert_eq!(
                cold.file
                    .resolve("journal", &cancel)
                    .await
                    .unwrap()
                    .unwrap()
                    .area,
                StorageArea::Live
            );
            assert!(cold.settle_move(&previous, &cancel).await.is_err());
        }
        cold.shutdown.shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn prepared_archive_rejects_a_different_wake_operation_and_retains_its_rollback() {
    let (_root, paths, storage, cancel) = fixture().await;
    let live = storage.file.claim("wake-bound", &cancel).await.unwrap();
    storage
        .file
        .save_metadata(&live, meta(), &cancel)
        .await
        .unwrap();
    let operation = Uuid::new_v4();
    let ticket = storage
        .begin_move_with_operation(&live, MoveDirection::Archive, operation, false, &cancel)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        storage
            .begin_move_with_operation(&live, MoveDirection::Archive, operation, false, &cancel)
            .await
            .unwrap(),
        Some(ticket.clone())
    );
    assert_eq!(
        storage
            .begin_move_with_operation(
                &live,
                MoveDirection::Archive,
                Uuid::new_v4(),
                false,
                &cancel
            )
            .await
            .unwrap_err()
            .kind,
        ErrorKind::Conflict
    );
    storage
        .retain_move_cancellation(&ticket, &cancel)
        .await
        .unwrap();
    assert_eq!(
        storage.move_disposition(&ticket, &cancel).await.unwrap(),
        MoveDisposition::Cancelling
    );
    storage.shutdown.shutdown().await.unwrap();
    let cold = open(paths, CancellationToken::new()).await.unwrap();
    assert_eq!(
        cold.pending_move("wake-bound", &cancel).await.unwrap(),
        Some(ticket.clone())
    );
    cold.acknowledge_move_cancellation(&ticket, &cancel)
        .await
        .unwrap();
    assert!(
        cold.pending_move("wake-bound", &cancel)
            .await
            .unwrap()
            .is_none()
    );
    let live = cold
        .file
        .resolve("wake-bound", &cancel)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(live.area, StorageArea::Live);
    assert!(cold.file.open_log(&live, &cancel).await.is_ok());
    cold.shutdown.shutdown().await.unwrap();
}

#[tokio::test]
async fn trace_never_turns_a_move_receipt_with_missing_placement_into_absence() {
    let (_root, paths, storage, cancel) = fixture().await;
    let live = storage.file.claim("trace-pending", &cancel).await.unwrap();
    storage
        .file
        .save_metadata(&live, meta(), &cancel)
        .await
        .unwrap();
    let ticket = storage
        .begin_move(&live, MoveDirection::Archive, &cancel)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        storage
            .trace_history()
            .open_reader("trace-pending", &cancel)
            .await
            .err()
            .unwrap()
            .kind,
        ErrorKind::WriteUncertain
    );
    fs::rename(
        paths.sessions.join("trace-pending"),
        paths.sessions.join("displaced"),
    )
    .unwrap();
    assert_eq!(
        storage
            .trace_history()
            .open_reader("trace-pending", &cancel)
            .await
            .err()
            .unwrap()
            .kind,
        ErrorKind::WriteUncertain
    );
    assert!(
        storage
            .trace_history()
            .open_reader("absent", &cancel)
            .await
            .unwrap()
            .is_none()
    );
    fs::rename(
        paths.sessions.join("displaced"),
        paths.sessions.join("trace-pending"),
    )
    .unwrap();
    storage.cancel_move(&ticket, &cancel).await.unwrap();
    storage.shutdown.shutdown().await.unwrap();
}
