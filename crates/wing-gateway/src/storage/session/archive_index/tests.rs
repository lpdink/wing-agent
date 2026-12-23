use super::*;
use crate::storage::tests::fixture;
use futures_util::TryStreamExt;
use std::{sync::Arc, time::Duration};

#[tokio::test(flavor = "current_thread")]
async fn stalled_index_serialization_does_not_consume_session_execution_slots() {
    let (_root, paths, storage, token) = fixture().await;
    let storage = Arc::new(storage);
    let fast = storage.file.claim("fast-index", &token).await.unwrap();
    let history = storage.file.open_log(&fast, &token).await.unwrap();
    for index in 0..8 {
        let id = format!("index-writer-{index}");
        let child = storage.file.claim(&id, &token).await.unwrap();
        storage
            .file
            .save_metadata(
                &child,
                serde_json::from_value(serde_json::json!({"session_name": id})).unwrap(),
                &token,
            )
            .await
            .unwrap();
    }
    let owner = storage
        .file_backend
        .archive_index
        .clone()
        .lock_owned()
        .await;
    let mut archivers = tokio::task::JoinSet::new();
    for index in 0..8 {
        let storage = storage.clone();
        let token = token.clone();
        archivers.spawn(async move {
            storage
                .file
                .archive(&format!("index-writer-{index}"), &token)
                .await
        });
    }
    tokio::time::timeout(Duration::from_secs(3), async {
        while (0..8).any(|index| !paths.sessions.join(format!(".archive/index-writer-{index}")).is_dir()) {
            tokio::task::yield_now().await;
        }
        let started = std::time::Instant::now();
        tokio::join!(history.append(vec![Document::new()], &token), tokio::time::sleep(Duration::from_millis(10))).0.unwrap();
        let rows = history.records(token.clone()).await.unwrap().try_collect::<Vec<_>>().await.unwrap();
        assert_eq!(rows, [Document::new()]);
        println!("eight moved archives waiting for the index, unrelated history and timer completed in {:?}", started.elapsed());
    }).await.unwrap();
    drop(owner);
    while let Some(result) = archivers.join_next().await {
        result.unwrap().unwrap();
    }
    assert_eq!(storage.archive_entries(&token).await.unwrap().len(), 8);
    storage.shutdown.shutdown().await.unwrap();
}
