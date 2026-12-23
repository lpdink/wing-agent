use super::*;
use crate::storage::{SessionBackend, open, tests::fixture};
use futures_util::TryStreamExt;
use serde_json::json;

#[tokio::test]
async fn creation_enumerates_confirmed_empty_sessions_and_preserves_initial_snapshot() {
    let (_tmp, paths, storage, cancel) = fixture().await;
    let data: Document = serde_json::from_value(json!({"workspace":"initial","creation":{"created_at":"2024-01-01T00:00:00","workspace":"initial","model_id":"first"}})).unwrap();
    for (backend, port) in [
        (SessionBackend::File, &storage.file),
        (SessionBackend::Memory, &storage.memory),
    ] {
        let id = if backend == SessionBackend::File {
            "empty-file"
        } else {
            "empty-memory"
        };
        let claimed = port.claim(id, &cancel).await.unwrap();
        assert!(
            storage
                .creations(backend, StorageArea::Live, cancel.clone())
                .await
                .unwrap()
                .try_next()
                .await
                .unwrap()
                .is_none()
        );
        port.save_metadata(&claimed, data.clone(), &cancel)
            .await
            .unwrap();
        let updated = serde_json::from_value(
            json!({"workspace":"later","creation":{"created_at":"2099-01-01T00:00:00"}}),
        )
        .unwrap();
        port.save_metadata(&claimed, updated, &cancel)
            .await
            .unwrap();
        let creation = storage
            .creations(backend, StorageArea::Live, cancel.clone())
            .await
            .unwrap()
            .try_next()
            .await
            .unwrap()
            .unwrap();
        assert_eq!(creation.metadata["creation"], data["creation"]);
        assert_eq!(creation.metadata["workspace"], "later");
        assert!(
            port.summaries(StorageArea::Live, cancel.clone())
                .await
                .unwrap()
                .try_next()
                .await
                .unwrap()
                .is_none()
        );
    }
    let legacy = paths.sessions.join("20240101-000000-legacy");
    fs::create_dir(&legacy).unwrap();
    fs::write(
        legacy.join(disk::METADATA),
        br#"{"last_interaction":"2024-01-01T00:01:00"}"#,
    )
    .unwrap();
    for (id, name, bytes) in [
        ("20240102-000000-empty", disk::HISTORY, b"".as_slice()),
        (
            "20240103-000000-damaged",
            disk::METADATA,
            b"{damaged".as_slice(),
        ),
    ] {
        let directory = paths.sessions.join(id);
        fs::create_dir(&directory).unwrap();
        fs::write(directory.join(name), bytes).unwrap();
    }
    let pending = storage.file.claim("in-flight", &cancel).await.unwrap();
    let path = paths.sessions.join("in-flight");
    let bytes = serde_json::to_vec(&data).unwrap();
    let receipt = PublicationReceipt::new(
        &pending.id,
        pending.generation,
        PublicationKind::Creation,
        &path,
        &bytes,
    )
    .unwrap();
    receipt.install(&path).unwrap();
    disk::sync_directory(&path).unwrap();
    disk::atomic(&path.join(disk::METADATA), &bytes).unwrap();
    storage.shutdown.shutdown().await.unwrap();
    let cold = open(paths, CancellationToken::new()).await.unwrap();
    let rows = cold
        .creations(SessionBackend::File, StorageArea::Live, cancel.clone())
        .await
        .unwrap()
        .try_collect::<Vec<_>>()
        .await
        .unwrap();
    assert_eq!(rows.len(), 4);
    for id in ["20240102-000000-empty", "20240103-000000-damaged"] {
        assert!(
            rows.iter()
                .any(|row| row.session.id == id && row.metadata.is_empty())
        );
    }
    assert!(
        rows.iter()
            .any(|row| row.session.id == "20240101-000000-legacy")
    );
    assert!(
        rows.iter()
            .any(|row| row.session.id == "empty-file"
                && row.metadata["creation"] == data["creation"])
    );
    assert!(
        cold.file
            .resolve("in-flight", &cancel)
            .await
            .unwrap()
            .is_none()
    );
    let pending = cold
        .pending_publication("in-flight", &cancel)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(pending, receipt);
    assert_eq!(
        cold.pending_publications(cancel.clone())
            .await
            .unwrap()
            .try_collect::<Vec<_>>()
            .await
            .unwrap(),
        [receipt]
    );
    assert_eq!(
        cold.settle_publication(&pending, &cancel)
            .await
            .unwrap()
            .unwrap()
            .generation,
        pending.generation()
    );
    assert_eq!(
        cold.creations(SessionBackend::File, StorageArea::Live, cancel.clone())
            .await
            .unwrap()
            .try_collect::<Vec<_>>()
            .await
            .unwrap()
            .len(),
        5
    );
    cold.shutdown.shutdown().await.unwrap();
}
