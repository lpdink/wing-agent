use std::time::Duration;

use futures_util::TryStreamExt;
use serde_json::json;

use super::*;
use crate::boundary::ErrorKind;
use crate::storage::{SessionBackend, open, tests::fixture};

fn document(value: serde_json::Value) -> Document {
    value.as_object().unwrap().clone()
}

#[tokio::test]
async fn full_and_filtered_summaries_share_only_the_authoritative_cut() {
    let (_root, paths, storage, cancel) = fixture().await;
    let a = storage.file.claim("a", &cancel).await.unwrap();
    let old = document(json!({"tags":["old"], "padding": "x".repeat(256 * 1024)}));
    storage
        .file
        .save_metadata(&a, old.clone(), &cancel)
        .await
        .unwrap();
    storage
        .file
        .open_log(&a, &cancel)
        .await
        .unwrap()
        .append(
            vec![document(
                json!({"role":"user","uuid":"initial","content":"Confirmed history title"}),
            )],
            &cancel,
        )
        .await
        .unwrap();
    let b = storage.file.claim("b", &cancel).await.unwrap();
    storage
        .file
        .save_metadata(&b, document(json!({"session_name":"another"})), &cancel)
        .await
        .unwrap();
    let owner = storage.file_backend.clone();
    let cap = owner.cap(&a).unwrap();
    let token = cancel.clone();
    let path = paths.sessions.join("a");
    let held_path = path.clone();
    let (ready, installed) = tokio::sync::oneshot::channel();
    let (entered, before_cut) = tokio::sync::oneshot::channel();
    let (prepare, start) = std::sync::mpsc::channel();
    let (finish, gate) = std::sync::mpsc::channel();
    let writer = tokio::spawn(async move {
        owner
            .at("a", &token, move |state| {
                entered.send(()).unwrap();
                start.recv_timeout(Duration::from_secs(10)).unwrap();
                let target = held_path.join(disk::METADATA);
                let (image, bytes) = stable_bytes(&target)?.unwrap();
                let cut = publish_cut(
                    &cap,
                    state,
                    &held_path,
                    &directory(&held_path)?,
                    &image,
                    bytes,
                )?
                .unwrap();
                let _published = Published(state.metadata_cut.clone());
                let new = br#"{"tags":["new"]}"#;
                let temporary = disk::stage_atomic(&target, new, true)?;
                *lock(&cut.staged)? = Some(staged_image(temporary.as_file(), new)?);
                temporary
                    .persist(&target)
                    .map_err(|error| disk::io(error.error))?;
                ready.send(()).unwrap();
                gate.recv_timeout(Duration::from_secs(10)).unwrap();
                disk::sync_directory(&held_path)
            })
            .await
            .unwrap();
    });
    before_cut.await.unwrap();
    let mut queued = std::pin::pin!(storage.summary(SessionBackend::File, &a, &cancel));
    assert!(futures_util::poll!(&mut queued).is_pending());
    prepare.send(()).unwrap();
    installed.await.unwrap();
    let reads = async {
        assert_eq!(queued.await.unwrap().unwrap().stored.metadata, old);
        let filtered = storage
            .summary(SessionBackend::File, &a, &cancel)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(filtered.stored.session.generation, a.generation);
        assert_eq!(filtered.stored.metadata, old);
        assert_eq!(
            filtered.stored.first_user_message.as_deref(),
            Some("Confirmed history title")
        );
        let full: Vec<_> = storage
            .file
            .summaries(StorageArea::Live, cancel.clone())
            .await
            .unwrap()
            .try_collect()
            .await
            .unwrap();
        assert_eq!(full.len(), 2);
        assert!(
            full.iter()
                .any(|row| row.session.id == "a" && row.metadata == old)
        );
        let creation: Vec<_> = storage
            .creations(SessionBackend::File, StorageArea::Live, cancel.clone())
            .await
            .unwrap()
            .try_collect()
            .await
            .unwrap();
        assert!(
            creation
                .iter()
                .any(|row| row.session.id == "a" && row.metadata == old)
        );
        let stale = StoredSession {
            id: "a".into(),
            area: StorageArea::Live,
            generation: a.generation.wrapping_add(1),
        };
        assert_eq!(
            storage
                .summary(SessionBackend::File, &stale, &cancel)
                .await
                .err()
                .unwrap()
                .kind,
            ErrorKind::Conflict
        );
        let cancelled = CancellationToken::new();
        cancelled.cancel();
        assert_eq!(
            storage
                .summary(SessionBackend::File, &a, &cancelled)
                .await
                .err()
                .unwrap()
                .kind,
            ErrorKind::Cancelled
        );
        let target = path.join(disk::METADATA);
        let replaced = path.join("actual");
        fs::rename(&target, &replaced).unwrap();
        fs::write(&target, br#"{"tags":["new"]}"#).unwrap();
        assert_eq!(
            storage
                .summary(SessionBackend::File, &a, &cancel)
                .await
                .err()
                .unwrap()
                .kind,
            ErrorKind::Conflict
        );
        fs::rename(&replaced, &target).unwrap();
    };
    tokio::time::timeout(Duration::from_secs(4), reads)
        .await
        .unwrap();
    finish.send(()).unwrap();
    writer.await.unwrap();
    assert_eq!(
        storage.file.metadata(&a, &cancel).await.unwrap().unwrap()["tags"],
        json!(["new"])
    );
    storage.shutdown.shutdown().await.unwrap();
}

#[tokio::test]
async fn cold_recovery_verifies_both_images_and_preserves_bad_proof() {
    for installed in [false, true] {
        let (_root, paths, storage, cancel) = fixture().await;
        let entry = storage.file.claim("receipt", &cancel).await.unwrap();
        storage
            .file
            .save_metadata(&entry, document(json!({"session_name":"old"})), &cancel)
            .await
            .unwrap();
        storage.shutdown.shutdown().await.unwrap();
        let path = paths.sessions.join("receipt");
        let target = path.join(disk::METADATA);
        let new = br#"{"session_name":"new"}"#;
        let temp = disk::stage_atomic(&target, new, true).unwrap();
        let (old, _) = stable_bytes(&target).unwrap().unwrap();
        let intent = Intent {
            version: 1,
            directory: directory(&path).unwrap(),
            old,
            next: staged_image(temp.as_file(), new).unwrap(),
        };
        let proof_path = path.join(INTENT);
        let proof = serde_json::to_vec(&intent).unwrap();
        disk::atomic(&proof_path, &proof).unwrap();
        disk::sync_directory(&path).unwrap();
        if installed {
            temp.persist(&target).unwrap();
        }
        let cold = open(paths, CancellationToken::new()).await.unwrap();
        let entry = cold
            .file
            .resolve("receipt", &cancel)
            .await
            .unwrap()
            .unwrap();
        let saved = path.join("saved-image");
        fs::rename(&target, &saved).unwrap();
        fs::write(&target, br#"{"session_name":"counterfeit"}"#).unwrap();
        assert_eq!(
            cold.file.metadata(&entry, &cancel).await.unwrap_err().kind,
            ErrorKind::WriteUncertain
        );
        assert_eq!(fs::read(&proof_path).unwrap(), proof);
        fs::rename(&saved, &target).unwrap();
        fs::write(&proof_path, b"broken").unwrap();
        assert_eq!(
            cold.file.metadata(&entry, &cancel).await.unwrap_err().kind,
            ErrorKind::WriteUncertain
        );
        assert_eq!(fs::read(&proof_path).unwrap(), b"broken");
        fs::write(&proof_path, proof).unwrap();
        assert_eq!(
            cold.file.metadata(&entry, &cancel).await.unwrap().unwrap()["session_name"],
            if installed { "new" } else { "old" }
        );
        assert!(!proof_path.exists());
        cold.shutdown.shutdown().await.unwrap();
    }
}
