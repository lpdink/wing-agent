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
        assert_eq!(found, [receipt.clone()]);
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
