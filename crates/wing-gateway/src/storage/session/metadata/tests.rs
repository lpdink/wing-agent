use std::{sync::mpsc, time::Duration};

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
                *lock(&cut.staged)? = Some(staged_image(
                    &temporary.as_file().metadata().map_err(disk::io)?,
                    new,
                ));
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
async fn deep_legacy_metadata_updates_keep_the_initial_creation_snapshot() {
    let (_root, paths, storage, cancel) = fixture().await;
    let entry = storage.file.claim("deep-metadata", &cancel).await.unwrap();
    let path = paths.sessions.join("deep-metadata/metadata.json");
    let tree = format!("{}true{}", "[".repeat(1500), "]".repeat(1500));
    let original = format!(
        r#"{{"session_name":"old","creation":{{"created_at":"2024-01-01T00:00:00","workspace":"initial","extra":{tree}}},"ignored":{tree}}}"#
    );
    fs::write(&path, &original).unwrap();
    storage.shutdown.shutdown().await.unwrap();

    let cold = open(paths, cancel.clone()).await.unwrap();
    let entry = cold
        .file
        .resolve(&entry.id, &cancel)
        .await
        .unwrap()
        .unwrap();
    let previous = cold.file.metadata(&entry, &cancel).await.unwrap().unwrap();
    assert_eq!(previous["session_name"], "old");
    assert_eq!(fs::read_to_string(&path).unwrap(), original);
    let mut update = document(json!({"session_name":"new","workspace":"updated"}));
    let deep = (0..1500).fold(json!(true), |value, _| {
        serde_json::Value::Array(vec![value])
    });
    update.insert("ignored".into(), deep);
    cold.file
        .save_metadata(&entry, update, &cancel)
        .await
        .unwrap();
    let saved: Document = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    assert_eq!(saved["session_name"], "new");
    assert_eq!(saved["workspace"], "updated");
    assert_eq!(
        saved["creation"],
        json!({"created_at":"2024-01-01T00:00:00","workspace":"initial"})
    );
    assert!(!saved.contains_key("ignored"));
    assert!(!path.with_file_name(INTENT).exists());
    cold.shutdown.shutdown().await.unwrap();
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
            next: staged_image(&temp.as_file().metadata().unwrap(), new),
        };
        let proof_path = path.join(INTENT);
        let proof = serde_json::to_vec(&intent).unwrap();
        disk::atomic(&proof_path, &proof).unwrap();
        disk::sync_directory(&path).unwrap();
        if installed {
            temp.persist(&target).unwrap();
        } else {
            drop(temp);
        }
        fs::write(paths.core.join("config.yaml"), "gateway: {}\n").unwrap();
        drop(crate::platform::InstanceLock::acquire(&paths, "metadata-fixture", 0).unwrap());
        let error = crate::storage::cutback::check(&paths).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("metadata update requires settlement"),
            "{error}"
        );
        assert_eq!(fs::read(&proof_path).unwrap(), proof);
        let cold = open(paths.clone(), CancellationToken::new()).await.unwrap();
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
        crate::storage::cutback::check(&paths).unwrap();
    }
}

fn stage_update(path: &Path, bytes: &[u8]) -> (Staged, Staged, Intent) {
    let target = path.join(disk::METADATA);
    let (old, _) = stable_bytes(&target).unwrap().unwrap();
    let data = Staged::write(&target, bytes, true).unwrap();
    let intent = Intent {
        version: 1,
        directory: directory(path).unwrap(),
        old,
        next: staged_image(&data.version, bytes),
    };
    let proof = Staged::write(
        &path.join(INTENT),
        &serde_json::to_vec(&intent).unwrap(),
        false,
    )
    .unwrap();
    (data, proof, intent)
}

#[test]
fn metadata_rechecks_synced_images_before_publishing_the_proof() {
    let old = br#"{"session_name":"old"}"#;
    let next = br#"{"session_name":"next"}"#;
    for change in [
        "old inode",
        "directory",
        "data stage",
        "proof stage",
        "proof name",
    ] {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("session");
        fs::create_dir(&path).unwrap();
        let target = path.join(disk::METADATA);
        let intent_path = path.join(INTENT);
        disk::atomic_visible(&target, old).unwrap();
        let (data, proof, intent) = stage_update(&path, next);
        sync_pair(
            || data.file.as_file().sync_all(),
            || proof.file.as_file().sync_all(),
        )
        .unwrap();
        let expected = match change {
            "old inode" => {
                fs::rename(&target, path.join("old-image")).unwrap();
                disk::atomic_visible(&target, old).unwrap();
                "does not match either update image"
            }
            "directory" => {
                fs::rename(&path, root.path().join("original")).unwrap();
                fs::create_dir(&path).unwrap();
                disk::atomic_visible(&target, old).unwrap();
                fs::write(proof.file.path(), b"replacement directory entry").unwrap();
                "directory replaced"
            }
            "data stage" => {
                fs::write(data.file.path(), b"mutated image").unwrap();
                "staged metadata update file changed"
            }
            "proof stage" => {
                let original = fs::read(proof.file.path()).unwrap();
                fs::rename(proof.file.path(), path.join("old-proof")).unwrap();
                disk::atomic(proof.file.path(), &original).unwrap();
                "staged metadata update file changed"
            }
            "proof name" => {
                disk::atomic(&intent_path, b"competing proof").unwrap();
                "storage I/O"
            }
            _ => unreachable!(),
        };
        let proof_stage = proof.file.path().to_owned();
        let error = install(&path, &target, data, proof, &intent).unwrap_err();
        assert!(error.detail.contains(expected), "{change}: {error}");
        assert_eq!(fs::read(&target).unwrap(), old, "{change}");
        if change == "proof name" {
            assert_eq!(error.kind, ErrorKind::Unavailable);
            let source = error
                .source
                .as_ref()
                .unwrap()
                .downcast_ref::<io::Error>()
                .unwrap();
            assert_eq!(source.kind(), io::ErrorKind::AlreadyExists);
            assert_eq!(fs::read(&intent_path).unwrap(), b"competing proof");
        } else {
            assert_eq!(error.kind, ErrorKind::Conflict);
            assert!(!intent_path.exists(), "{change}");
        }
        if change == "directory" {
            assert_eq!(
                fs::read(&proof_stage).unwrap(),
                b"replacement directory entry"
            );
        } else if change == "proof stage" {
            assert_eq!(
                fs::read(&proof_stage).unwrap(),
                fs::read(path.join("old-proof")).unwrap()
            );
        }
    }
}

#[cfg(target_os = "linux")]
#[test]
fn metadata_sync_pair_overlaps_and_joins_after_real_sync_errors() {
    for fail_data in [true, false] {
        let root = tempfile::tempdir().unwrap();
        let path = root.path();
        let target = path.join(disk::METADATA);
        let old = br#"{"session_name":"old"}"#;
        disk::atomic_visible(&target, old).unwrap();
        let error = Staged::write(&target.join(INTENT), b"proof", false)
            .err()
            .expect("a regular file cannot contain a staging directory");
        assert_eq!(error.kind, ErrorKind::Unavailable);
        assert_eq!(
            error
                .source
                .unwrap()
                .downcast::<io::Error>()
                .unwrap()
                .kind(),
            io::ErrorKind::NotADirectory
        );
        let (data, proof, _) = stage_update(path, br#"{"session_name":"next"}"#);
        let invalid = fs::File::open("/dev/null").unwrap();
        let (data_entered, data_started) = mpsc::channel();
        let (proof_entered, proof_started) = mpsc::channel();
        let (data_done, data_settled) = mpsc::channel();
        let (data_file, proof_file) = if fail_data {
            (&invalid, proof.file.as_file())
        } else {
            (data.file.as_file(), &invalid)
        };
        let error = sync_pair(
            move || {
                data_entered.send(()).unwrap();
                proof_started.recv_timeout(Duration::from_secs(10)).unwrap();
                let result = data_file.sync_all();
                data_done.send(()).unwrap();
                result
            },
            || {
                data_started.recv_timeout(Duration::from_secs(10)).unwrap();
                proof_entered.send(()).unwrap();
                proof_file.sync_all()
            },
        )
        .unwrap_err();
        assert_eq!(error.kind, ErrorKind::Unavailable);
        let source = error
            .source
            .as_ref()
            .unwrap()
            .downcast_ref::<io::Error>()
            .unwrap();
        assert_eq!(source.raw_os_error(), Some(libc::EINVAL));
        assert_eq!(data_settled.try_recv(), Ok(()));
        assert_eq!(fs::read(&target).unwrap(), old);
        assert!(!path.join(INTENT).exists());
    }
}

#[tokio::test]
async fn accepted_metadata_write_keeps_its_lane_through_cancel_and_archive() {
    let (_root, paths, storage, cancel) = fixture().await;
    let store = &storage.file;
    let session = store.claim("metadata-writer", &cancel).await.unwrap();
    let old = document(json!({"session_name":"old"}));
    store
        .save_metadata(&session, old.clone(), &cancel)
        .await
        .unwrap();
    store
        .open_log(&session, &cancel)
        .await
        .unwrap()
        .append(
            vec![document(
                json!({"role":"user","uuid":"input","content":"keep"}),
            )],
            &cancel,
        )
        .await
        .unwrap();
    let next = br#"{"session_name":"accepted"}"#;
    let path = paths.sessions.join("metadata-writer");
    let held = path.clone();
    let (data_entered, data_started) = tokio::sync::oneshot::channel();
    let (proof_entered, proof_started) = tokio::sync::oneshot::channel();
    let (data_release, data_gate) = mpsc::channel();
    let owner = storage.file_backend.clone();
    let write_cancel = CancellationToken::new();
    let token = write_cancel.clone();
    let writer = tokio::spawn(async move {
        owner
            .at("metadata-writer", &token, move |_| {
                let (data, proof, intent) = stage_update(&held, next);
                let data_file = data.file.as_file();
                sync_pair(
                    move || {
                        data_entered.send(()).unwrap();
                        data_gate.recv_timeout(Duration::from_secs(10)).unwrap();
                        data_file.sync_all()
                    },
                    || {
                        proof.file.as_file().sync_all()?;
                        proof_entered.send(()).unwrap();
                        Ok(())
                    },
                )?;
                install(&held, &held.join(disk::METADATA), data, proof, &intent)
            })
            .await
    });
    tokio::time::timeout(Duration::from_secs(5), async {
        data_started.await.unwrap();
        proof_started.await.unwrap();
    })
    .await
    .unwrap();
    write_cancel.cancel();
    let target = path.join(disk::METADATA);
    assert_eq!(disk::read_metadata(&target).unwrap(), Some(old));
    assert!(!path.join(INTENT).exists());
    assert!(!writer.is_finished());
    let later = CancellationToken::new();
    let mut queued = std::pin::pin!(store.save_metadata(
        &session,
        document(json!({"session_name":"cancelled"})),
        &later
    ));
    assert!(futures_util::poll!(&mut queued).is_pending());
    later.cancel();
    assert_eq!(queued.await.unwrap_err().kind, ErrorKind::Cancelled);
    let mut archive = std::pin::pin!(store.archive("metadata-writer", &cancel));
    assert!(futures_util::poll!(&mut archive).is_pending());
    data_release.send(()).unwrap();
    writer.await.unwrap().unwrap();
    archive.await.unwrap();
    let archived = store
        .resolve("metadata-writer", &cancel)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(archived.area, StorageArea::Archived);
    assert_eq!(
        store.metadata(&archived, &cancel).await.unwrap().unwrap()["session_name"],
        "accepted"
    );
    store.restore("metadata-writer", &cancel).await.unwrap();
    let restored = store
        .resolve("metadata-writer", &cancel)
        .await
        .unwrap()
        .unwrap();
    assert_ne!(restored.generation, archived.generation);
    assert_eq!(
        store.metadata(&restored, &cancel).await.unwrap().unwrap()["session_name"],
        "accepted"
    );
    assert!(!path.join(INTENT).exists());
    storage.shutdown.shutdown().await.unwrap();
}
