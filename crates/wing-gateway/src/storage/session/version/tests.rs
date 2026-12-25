use super::*;
use crate::boundary::Document;
use crate::storage::{SessionBackend, tests::fixture};
use serde_json::json;

fn row(id: &str) -> Document {
    serde_json::from_value(json!({"uuid":id,"role":"user","content":id})).unwrap()
}

#[tokio::test]
async fn comparison_fences_replaced_or_truncated_history_without_creating_a_tail() {
    let (_tmp, paths, storage, cancel) = fixture().await;
    let backend = SessionBackend::File;
    let session = storage.file.claim("compare", &cancel).await.unwrap();
    let initial = storage
        .history_boundary(backend, &session, &cancel)
        .await
        .unwrap();
    assert_eq!(initial.confirmed_bytes(), Some(0));
    storage
        .compare_and_append(backend, &session, &initial, vec![row("first")], &cancel)
        .await
        .unwrap();
    let current = storage
        .history_boundary(backend, &session, &cancel)
        .await
        .unwrap();
    let path = paths.sessions.join("compare/history.jsonl");
    let bytes = fs::read(&path).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o640)).unwrap();
    }
    let writer = storage
        .tracked_history(backend, &session, &cancel)
        .await
        .unwrap();
    writer
        .prepare(vec![row("second")])
        .unwrap()
        .commit_if(&current, &cancel)
        .await
        .unwrap();
    let current = storage
        .history_boundary(backend, &session, &cancel)
        .await
        .unwrap();
    let changed_path = path.with_extension("previous");
    fs::rename(&path, &changed_path).unwrap();
    fs::copy(&changed_path, &path).unwrap();
    let wrong = writer.prepare(vec![row("forbidden")]).unwrap();
    let ticket = wrong.ticket();
    assert_eq!(
        wrong.commit_if(&current, &cancel).await.unwrap_err().kind,
        ErrorKind::HistoryChanged
    );
    assert_eq!(
        storage
            .verify_append(backend, &session, &ticket, &cancel)
            .await
            .unwrap(),
        append::AppendOutcome::RolledBack
    );
    assert!(
        storage
            .pending_append(backend, &session, &cancel)
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(fs::read(&path).unwrap(), fs::read(&changed_path).unwrap());
    let current = storage
        .history_boundary(backend, &session, &cancel)
        .await
        .unwrap();
    fs::OpenOptions::new()
        .write(true)
        .open(&path)
        .unwrap()
        .set_len(bytes.len() as u64)
        .unwrap();
    assert_eq!(
        storage
            .compare_and_append(backend, &session, &current, vec![row("none")], &cancel)
            .await
            .unwrap_err()
            .kind,
        ErrorKind::HistoryChanged
    );
    assert_eq!(fs::read(&path).unwrap(), bytes);
    storage.shutdown.shutdown().await.unwrap();
}

#[tokio::test]
async fn exactly_one_concurrent_batch_uses_a_boundary_in_each_backend() {
    let (_tmp, paths, storage, cancel) = fixture().await;
    for (backend, owner) in [
        (SessionBackend::File, &storage.file),
        (SessionBackend::Memory, &storage.memory),
    ] {
        let id = if backend == SessionBackend::File {
            "file-cas"
        } else {
            "memory-cas"
        };
        let session = owner.claim(id, &cancel).await.unwrap();
        let version = storage
            .history_boundary(backend, &session, &cancel)
            .await
            .unwrap();
        let writer = storage
            .tracked_history(backend, &session, &cancel)
            .await
            .unwrap();
        let bulk = (0..4097)
            .map(|index| row(&format!("batch-{index}")))
            .collect::<Vec<_>>();
        storage
            .compare_and_append(backend, &session, &version, bulk, &cancel)
            .await
            .unwrap();
        let version = storage
            .history_boundary(backend, &session, &cancel)
            .await
            .unwrap();
        let a = writer.prepare(vec![row("a")]).unwrap();
        let b = writer.prepare(vec![row("b")]).unwrap();
        let (a, b) = tokio::join!(
            a.commit_if(&version, &cancel),
            b.commit_if(&version, &cancel)
        );
        let failure = match (a, b) {
            (Ok(()), Err(error)) | (Err(error), Ok(())) => error,
            _ => panic!("one accepted append"),
        };
        assert_eq!(failure.kind, ErrorKind::HistoryChanged);
        if backend == SessionBackend::File {
            assert!(
                !paths
                    .sessions
                    .join(id)
                    .join(".append-pending.json")
                    .exists()
            );
        }
    }
    storage.shutdown.shutdown().await.unwrap();
}
