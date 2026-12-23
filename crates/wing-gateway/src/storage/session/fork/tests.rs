use std::{io, sync::mpsc, time::Duration};

use super::*;
use crate::storage::{SessionBackend, tests::fixture};

#[tokio::test]
async fn unobserved_publish_stops_before_rename_and_sync_failure_remains_settleable() {
    let (_root, paths, storage, token) = fixture().await;
    let backend = SessionBackend::File;
    let stage = storage
        .begin_fork(backend, "dropped-before", &token)
        .await
        .unwrap();
    stage
        .save_metadata(
            serde_json::from_value(serde_json::json!({"session_name": "fork"})).unwrap(),
            &token,
        )
        .await
        .unwrap();
    let ticket = stage.publish_ticket();
    assert_eq!(
        ticket.settle(&token).await.err().unwrap().kind,
        ErrorKind::WriteUncertain
    );
    let (started, entered) = oneshot::channel();
    let (release, paused) = mpsc::channel();
    let request = token.clone();
    let caller = tokio::spawn(async move {
        stage
            .publish_with(
                &request,
                move || {
                    started.send(()).unwrap();
                    paused.recv_timeout(Duration::from_secs(5)).unwrap();
                    Ok(())
                },
                sync_publication,
            )
            .await
    });
    entered.await.unwrap();
    caller.abort();
    let _ = caller.await;
    release.send(()).unwrap();
    storage.shutdown.shutdown().await.unwrap();
    assert!(!paths.sessions.join("dropped-before").exists());
    assert_eq!(
        fs::read_dir(paths.sessions.join(".fork-staging/names"))
            .unwrap()
            .count(),
        0
    );

    let (_root, paths, storage, token) = fixture().await;
    let stage = storage
        .begin_fork(backend, "installed", &token)
        .await
        .unwrap();
    stage
        .save_metadata(
            serde_json::from_value(serde_json::json!({"session_name": "fork"})).unwrap(),
            &token,
        )
        .await
        .unwrap();
    let ticket = stage.publish_ticket();
    let history = stage.history.clone();
    let error = stage
        .publish_with(
            &token,
            || Ok(()),
            |_, _| {
                Err(super::super::write_uncertain(disk::io(io::Error::other(
                    "parent fsync failed",
                ))))
            },
        )
        .await
        .err()
        .unwrap();
    assert_eq!(error.kind, ErrorKind::WriteUncertain);
    assert!(paths.sessions.join("installed/metadata.json").is_file());
    assert!(
        storage
            .file
            .resolve("installed", &token)
            .await
            .unwrap()
            .is_none()
    );
    let pending = storage
        .pending_publication("installed", &token)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        history
            .append(vec![Document::new()], &token)
            .await
            .err()
            .unwrap()
            .kind,
        ErrorKind::WriteUncertain
    );
    assert_eq!(
        ticket.settle(&token).await.unwrap().unwrap().generation,
        pending.generation()
    );
    assert_eq!(
        ticket.settle(&token).await.unwrap().unwrap().generation,
        pending.generation()
    );
    history.append(vec![Document::new()], &token).await.unwrap();
    storage.shutdown.shutdown().await.unwrap();
}

#[tokio::test]
async fn installed_fork_stays_hidden_from_storage_consumers_until_cold_settlement() {
    use futures_util::TryStreamExt;
    let (_tmp, paths, storage, cancel) = fixture().await;
    let stage = storage
        .begin_fork(SessionBackend::File, "cold-fork", &cancel)
        .await
        .unwrap();
    let generation = stage.generation();
    stage.save_metadata(serde_json::from_value(serde_json::json!({"forked_from":"parent", "creation":{"created_at":"2020-01-01T00:00:00","workspace":"initial"}})).unwrap(), &cancel).await.unwrap();
    let error = stage
        .publish_with(
            &cancel,
            || Ok(()),
            |_, _| {
                Err(super::super::write_uncertain(disk::io(io::Error::other(
                    "injected parent sync fault",
                ))))
            },
        )
        .await
        .err()
        .unwrap();
    assert_eq!(error.kind, ErrorKind::WriteUncertain);
    let check = async |store: &crate::storage::Storage| {
        assert!(
            store
                .file
                .resolve("cold-fork", &cancel)
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            store
                .creations(SessionBackend::File, StorageArea::Live, cancel.clone())
                .await
                .unwrap()
                .try_next()
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            store
                .history
                .sessions(StorageArea::Live, cancel.clone())
                .await
                .unwrap()
                .try_next()
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            store
                .history
                .open_reader("cold-fork", &cancel)
                .await
                .unwrap()
                .is_none()
        );
    };
    check(&storage).await;
    storage.shutdown.shutdown().await.unwrap();
    let cold = crate::storage::open(paths, CancellationToken::new())
        .await
        .unwrap();
    check(&cold).await;
    let receipt = cold
        .pending_publication("cold-fork", &cancel)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(receipt.generation(), generation);
    assert_eq!(receipt.kind(), publication::PublicationKind::Fork);
    let committed = cold
        .settle_publication(&receipt, &cancel)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(committed.generation, generation);
    assert!(
        cold.pending_publication("cold-fork", &cancel)
            .await
            .unwrap()
            .is_none()
    );
    let row = cold
        .creations(SessionBackend::File, StorageArea::Live, cancel.clone())
        .await
        .unwrap()
        .try_next()
        .await
        .unwrap()
        .unwrap();
    assert_eq!(row.metadata["creation"]["workspace"], "initial");
    assert!(
        cold.file
            .summaries(StorageArea::Live, cancel.clone())
            .await
            .unwrap()
            .try_next()
            .await
            .unwrap()
            .is_none()
    );
    cold.shutdown.shutdown().await.unwrap();
}
