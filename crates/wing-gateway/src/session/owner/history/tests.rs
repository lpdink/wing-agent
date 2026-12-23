#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;

use super::*;
use crate::boundary::config::Paths;

#[tokio::test]
async fn session_large_batches_use_one_confirmed_append_in_both_backends() {
    let root = tempfile::tempdir().unwrap();
    let cancel = CancellationToken::new();
    let paths = Paths {
        core: root.path().join("core"),
        sessions: root.path().join("sessions"),
    };
    let storage = Arc::new(crate::storage::open(paths, cancel.clone()).await.unwrap());
    for (backend, store, id) in [
        (SessionBackend::File, &storage.file, "large-file"),
        (SessionBackend::Memory, &storage.memory, "large-memory"),
    ] {
        let entry = store.claim(id, &cancel).await.unwrap();
        let history = StorageHistory::new(storage.clone(), backend, entry);
        history.capture(&cancel).await.unwrap();
        let mut start = 0;
        for count in [4096, 4097] {
            let records = (start..start + count)
                .map(|value| {
                    object(json!({"uuid":format!("row-{value}"),"role":"user","content":"data"}))
                })
                .collect();
            history.verify_physical(&cancel).await.unwrap();
            let (result, fenced) = history.append(records, &cancel).await;
            result.unwrap();
            assert!(!fenced);
            history.confirm_physical(true).await.unwrap();
            start += count;
        }
        let log = store.open_log(&history.entry, &cancel).await.unwrap();
        let records = log.records(cancel.child_token()).await.unwrap();
        let rows = records.collect::<Vec<_>>().await;
        assert_eq!(rows.len(), 8193);
        for (index, row) in rows.into_iter().enumerate() {
            assert_eq!(row.unwrap()["uuid"], format!("row-{index}"));
        }
    }
    storage.shutdown.shutdown().await.unwrap();
}

#[tokio::test]
async fn session_physical_history_verification_rejects_inode_swap_and_truncation() {
    let root = tempfile::tempdir().unwrap();
    let cancel = CancellationToken::new();
    let paths = Paths {
        core: root.path().join("core"),
        sessions: root.path().join("sessions"),
    };
    let sessions = paths.sessions.clone();
    let storage = Arc::new(crate::storage::open(paths, cancel.clone()).await.unwrap());
    for (id, replace) in [
        ("finishing-with-truncate", false),
        ("finishing-with-swap", true),
    ] {
        let entry = storage.file.claim(id, &cancel).await.unwrap();
        let history = StorageHistory::new(storage.clone(), SessionBackend::File, entry);
        history.capture(&cancel).await.unwrap();
        let first = object(json!({"uuid":"first","role":"user","content":"hello"}));
        history.append(vec![first], &cancel).await.0.unwrap();
        history.confirm_physical(true).await.unwrap();
        history.verify_physical(&cancel).await.unwrap();
        let file = sessions.join(id).join("history.jsonl");
        #[cfg(unix)]
        {
            std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o400)).unwrap();
            history.verify_physical(&cancel).await.unwrap();
        }
        if replace {
            let old = file.with_extension("original");
            std::fs::rename(&file, &old).unwrap();
            std::fs::copy(old, &file).unwrap();
        } else {
            #[cfg(unix)]
            std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600)).unwrap();
            std::fs::File::options()
                .write(true)
                .open(file)
                .unwrap()
                .set_len(0)
                .unwrap();
        }
        assert_eq!(
            history.verify_physical(&cancel).await.unwrap_err().kind,
            ErrorKind::WriteUncertain
        );
    }
    storage.shutdown.shutdown().await.unwrap();
}
