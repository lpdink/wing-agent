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

#[tokio::test]
async fn index_projections_complete_past_the_old_waiter_limit() {
    let (_root, paths, storage, cancel) = fixture().await;
    let owner = &storage.file_backend;
    let mut receipts = Vec::new();
    for i in 0..10 {
        let id = format!("project-{i}");
        let entry = storage.file.claim(&id, &cancel).await.unwrap();
        storage
            .file
            .save_metadata(
                &entry,
                serde_json::from_value(serde_json::json!({"session_name": id})).unwrap(),
                &cancel,
            )
            .await
            .unwrap();
        let receipt = storage
            .begin_move(&entry, crate::storage::MoveDirection::Archive, &cancel)
            .await
            .unwrap()
            .unwrap();
        assert!(
            storage
                .settle_move(&receipt, &cancel)
                .await
                .unwrap()
                .index_updated
        );
        receipts.push(receipt);
    }
    fs::remove_file(paths.sessions.join(".archive/index.json")).unwrap();
    let guard = owner.archive_index.lock().await;
    let mut projections = Vec::new();
    for receipt in &receipts {
        let mut projection = Box::pin(owner.update_archive_index(receipt, &cancel));
        assert!(futures_util::poll!(&mut projection).is_pending());
        projections.push(projection);
    }
    drop(guard);
    for projection in projections {
        assert!(projection.await);
    }
    assert_eq!(
        read(&paths.sessions.join(".archive"))
            .unwrap()
            .entries
            .len(),
        receipts.len()
    );
    for receipt in receipts {
        assert!(storage.acknowledge_move(&receipt, &cancel).await.unwrap());
    }
    assert_eq!(storage.archive_entries(&cancel).await.unwrap().len(), 10);
    storage.shutdown.shutdown().await.unwrap();
}

#[tokio::test]
async fn large_catalog_is_written_and_reopened() {
    let (_root, paths, storage, cancel) = fixture().await;
    let root = paths.sessions.join(".archive");
    fs::create_dir(&root).unwrap();
    let rows = [ArchiveEntry {
        id: "large-index".into(),
        name: Some("p".repeat(64 * 1024 * 1024)),
        ..Default::default()
    }];
    let jobs = &storage.file_backend.jobs;
    jobs.run(&cancel, move || {
        write(&root, &rows)?;
        assert!(fs::metadata(root.join("index.json")).unwrap().len() > 64 * 1024 * 1024);
        assert_eq!(read(&root)?.entries, rows);
        Ok(())
    })
    .await
    .unwrap();
    storage.shutdown.shutdown().await.unwrap();
}

#[tokio::test]
async fn retaining_many_session_lanes_does_not_reject_an_independent_claim() {
    let (_root, _paths, storage, cancel) = fixture().await;
    let owner = &storage.file_backend;
    let held: Vec<_> = (0..65_536)
        .map(|index| owner.lane(&format!("held-{index}")).unwrap())
        .collect();
    let entry = storage.file.claim("new-entry", &cancel).await.unwrap();
    let log = storage.file.open_log(&entry, &cancel).await.unwrap();
    let row = serde_json::from_value(serde_json::json!({"role":"user","content":"new"})).unwrap();
    log.append(vec![row], &cancel).await.unwrap();
    assert_eq!(owner.lane_count(), 65_537);
    assert_eq!(
        log.records(cancel.clone())
            .await
            .unwrap()
            .try_collect::<Vec<_>>()
            .await
            .unwrap()[0]["content"],
        "new"
    );
    drop(held);
    assert_eq!(owner.lane_count(), 1);
    storage.shutdown.shutdown().await.unwrap();
}

#[tokio::test]
async fn unrelated_live_publications_leave_archive_read_cuts_valid() {
    let (_root, _paths, storage, cancel) = fixture().await;
    let entry = storage.file.claim("fixed-archive", &cancel).await.unwrap();
    let metadata =
        |name| serde_json::from_value(serde_json::json!({"session_name": name})).unwrap();
    storage
        .file
        .save_metadata(&entry, metadata("archive"), &cancel)
        .await
        .unwrap();
    storage
        .file
        .archive("fixed-archive", &cancel)
        .await
        .unwrap();
    let owner = &storage.file_backend;
    let (before, old_rev) = owner.archive_snapshot(&cancel).await.unwrap();
    for index in 0..4 {
        let id = format!("unrelated-{index}");
        let live = storage.file.claim(&id, &cancel).await.unwrap();
        storage
            .file
            .save_metadata(&live, metadata("unrelated"), &cancel)
            .await
            .unwrap();
        assert!(
            storage
                .file
                .metadata(&live, &cancel)
                .await
                .unwrap()
                .is_some()
        );
        assert_eq!(
            owner.archive_snapshot(&cancel).await.unwrap(),
            (before.clone(), old_rev)
        );
    }
    let stage = storage
        .begin_fork(
            crate::storage::SessionBackend::File,
            "fork-unrelated",
            &cancel,
        )
        .await
        .unwrap();
    stage
        .save_metadata(metadata("fork"), &cancel)
        .await
        .unwrap();
    stage.publish(&cancel).await.unwrap();
    assert_eq!(
        owner.archive_snapshot(&cancel).await.unwrap(),
        (before, old_rev)
    );
    storage
        .file
        .restore("fixed-archive", &cancel)
        .await
        .unwrap();
    let (after, revision) = owner.archive_snapshot(&cancel).await.unwrap();
    assert!(after.is_empty());
    assert_ne!(old_rev, revision);
    storage.shutdown.shutdown().await.unwrap();
}

#[tokio::test]
async fn archive_catalog_cut_cancels_a_waiting_move_and_preserves_summary_generation() {
    let (_root, paths, storage, cancel) = fixture().await;
    let id = "archive-cut";
    let entry = storage.file.claim(id, &cancel).await.unwrap();
    storage
        .file
        .save_metadata(
            &entry,
            serde_json::from_value(serde_json::json!({"session_name":"original"})).unwrap(),
            &cancel,
        )
        .await
        .unwrap();
    storage.file.archive(id, &cancel).await.unwrap();
    let owner = &storage.file_backend;
    let guard = owner.moves.catalog_cut.write().await;
    let request = cancel.child_token();
    let mut restore = Box::pin(storage.file.restore(id, &request));
    assert!(futures_util::poll!(&mut restore).is_pending());
    let independent = storage.file.claim("live-peer", &cancel).await.unwrap();
    let log = storage.file.open_log(&independent, &cancel).await.unwrap();
    log.append(vec![Document::new()], &cancel).await.unwrap();
    request.cancel();
    assert_eq!(restore.await.unwrap_err().kind, ErrorKind::Cancelled);
    assert!(paths.sessions.join(".archive").join(id).is_dir());
    drop(guard);
    let summaries = owner.archived_summaries(cancel.clone()).await.unwrap();
    let cut = summaries.try_collect::<Vec<_>>().await.unwrap();
    assert_eq!(cut.len(), 1);
    assert_eq!(cut[0].first_user_message.as_deref(), Some("original"));
    storage.file.restore(id, &cancel).await.unwrap();
    let restored = storage.file.resolve(id, &cancel).await.unwrap().unwrap();
    storage
        .file
        .save_metadata(
            &restored,
            serde_json::from_value(serde_json::json!({"session_name":"updated"})).unwrap(),
            &cancel,
        )
        .await
        .unwrap();
    storage.file.archive(id, &cancel).await.unwrap();
    let fresh = owner
        .archived_summaries(cancel.clone())
        .await
        .unwrap()
        .try_collect::<Vec<_>>()
        .await
        .unwrap();
    assert_eq!(fresh.len(), 1);
    assert_eq!(fresh[0].first_user_message.as_deref(), Some("updated"));
    assert_ne!(fresh[0].session.generation, cut[0].session.generation);
    assert_eq!(
        owner
            .summary(&cut[0].session, &cancel)
            .await
            .err()
            .unwrap()
            .kind,
        ErrorKind::Conflict
    );
    storage.shutdown.shutdown().await.unwrap();
}
