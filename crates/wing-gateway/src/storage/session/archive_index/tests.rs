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
    let original = storage
        .begin_move(&entry, crate::storage::MoveDirection::Archive, &cancel)
        .await
        .unwrap()
        .unwrap();
    let initial = storage.settle_move(&original, &cancel).await.unwrap();
    assert!(initial.index_updated);
    assert!(storage.acknowledge_move(&original, &cancel).await.unwrap());
    let owner = &storage.file_backend;
    let archived = initial.session;
    let independent = storage.file.claim("live-peer", &cancel).await.unwrap();
    storage
        .file
        .save_metadata(
            &independent,
            serde_json::from_value(serde_json::json!({"session_name":"peer"})).unwrap(),
            &cancel,
        )
        .await
        .unwrap();
    let lane = owner.lane(id).unwrap();
    let held = lane.lane.order.lock().await;
    let request = cancel.child_token();
    let restore = storage.begin_move(&archived, crate::storage::MoveDirection::Restore, &request);
    tokio::pin!(restore);
    assert!(futures_util::poll!(&mut restore).is_pending());
    let (ready, scan_started) = tokio::sync::oneshot::channel();
    *owner.moves.archive_scan_ready.lock().unwrap() = Some(ready);
    let listing_cancel = cancel.child_token();
    let listing = owner.archived_summaries(listing_cancel.clone());
    tokio::pin!(listing);
    tokio::select! {
        _ = &mut listing => panic!("listing completed before the archived lane was released"),
        result = tokio::time::timeout(Duration::from_secs(5), scan_started) => result.unwrap().unwrap(),
    }
    assert!(futures_util::poll!(&mut listing).is_pending());
    let receipt = tokio::time::timeout(Duration::from_secs(5), async {
        let receipt = storage
            .begin_move(
                &independent,
                crate::storage::MoveDirection::Archive,
                &cancel,
            )
            .await
            .unwrap()
            .unwrap();
        let settled = storage.settle_move(&receipt, &cancel).await.unwrap();
        assert!(settled.index_updated);
        assert_eq!(settled.session.area, StorageArea::Archived);
        assert!(storage.acknowledge_move(&receipt, &cancel).await.unwrap());
        assert!(
            storage
                .pending_move("live-peer", &cancel)
                .await
                .unwrap()
                .is_none()
        );
        receipt
    })
    .await
    .expect("independent archive must commit and ACK while A is held");
    assert!(paths.sessions.join(".archive/live-peer").is_dir());
    assert!(paths.sessions.join(".archive").join(id).is_dir());
    assert!(futures_util::poll!(&mut listing).is_pending());
    request.cancel();
    listing_cancel.cancel();
    assert_eq!(restore.await.err().unwrap().kind, ErrorKind::Cancelled);
    assert_eq!(listing.await.err().unwrap().kind, ErrorKind::Cancelled);
    drop(held);
    assert!(storage.pending_move(id, &cancel).await.unwrap().is_none());
    let peer = storage
        .archive_entries(&cancel)
        .await
        .unwrap()
        .into_iter()
        .find(|row| row.id == "live-peer")
        .unwrap();
    assert_eq!(
        peer.archived_at,
        receipt.archive_entry().unwrap().archived_at
    );
    storage.file.restore("live-peer", &cancel).await.unwrap();
    let summaries = owner.archived_summaries(cancel.clone()).await.unwrap();
    let cut = summaries.try_collect::<Vec<_>>().await.unwrap();
    assert_eq!(cut.len(), 1);
    assert_eq!(cut[0].first_user_message.as_deref(), Some("original"));
    let original_time = original.archive_entry().unwrap().archived_at.unwrap();
    assert_eq!(cut[0].metadata["archived_at"], original_time);
    let held = lane.lane.order.lock().await;
    let next_move = storage.begin_move(
        &cut[0].session,
        crate::storage::MoveDirection::Restore,
        &cancel,
    );
    tokio::pin!(next_move);
    assert!(futures_util::poll!(&mut next_move).is_pending());
    let (ready, scan_started) = tokio::sync::oneshot::channel();
    *owner.moves.archive_scan_ready.lock().unwrap() = Some(ready);
    let listing = owner.archived_summaries(cancel.clone());
    tokio::pin!(listing);
    tokio::select! {
        _ = &mut listing => panic!("listing bypassed the held candidate lane"),
        result = tokio::time::timeout(Duration::from_secs(5), scan_started) => result.unwrap().unwrap(),
    }
    drop(held);
    let restore_receipt = next_move.await.unwrap().unwrap();
    assert!(
        listing
            .await
            .unwrap()
            .try_collect::<Vec<_>>()
            .await
            .unwrap()
            .is_empty()
    );
    let restored = storage
        .settle_move(&restore_receipt, &cancel)
        .await
        .unwrap();
    assert!(restored.index_updated);
    assert!(
        storage
            .acknowledge_move(&restore_receipt, &cancel)
            .await
            .unwrap()
    );
    let restored = restored.session;
    assert_eq!(restored.area, StorageArea::Live);
    assert_eq!(cut[0].metadata["archived_at"], original_time);
    storage
        .file
        .save_metadata(
            &restored,
            serde_json::from_value(serde_json::json!({"session_name":"updated"})).unwrap(),
            &cancel,
        )
        .await
        .unwrap();
    let rearchive = storage
        .begin_move(&restored, crate::storage::MoveDirection::Archive, &cancel)
        .await
        .unwrap()
        .unwrap();
    let replaced = storage.settle_move(&rearchive, &cancel).await.unwrap();
    assert!(replaced.index_updated);
    assert!(storage.acknowledge_move(&rearchive, &cancel).await.unwrap());
    assert!(storage.pending_move(id, &cancel).await.unwrap().is_none());
    let fresh = owner
        .archived_summaries(cancel.clone())
        .await
        .unwrap()
        .try_collect::<Vec<_>>()
        .await
        .unwrap();
    assert_eq!(fresh.len(), 1);
    assert_eq!(fresh[0].first_user_message.as_deref(), Some("updated"));
    let new_time = rearchive.archive_entry().unwrap().archived_at.unwrap();
    assert_eq!(fresh[0].metadata["archived_at"], new_time);
    assert_eq!(fresh[0].session.generation, replaced.session.generation);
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
    eprintln!(
        "B committed and acknowledged during A's lane wait; A cancellation, stale cut, restore and rearchive verified"
    );
    storage.shutdown.shutdown().await.unwrap();
}

#[tokio::test]
async fn archive_rebuild_only_uses_history_for_rows_that_need_it() {
    let (_root, paths, storage, cancel) = fixture().await;
    let archive = paths.sessions.join(".archive");
    for (id, metadata) in [
        ("named", br#"{"session_name":"kept title"}"#.as_slice()),
        ("unnamed", b"{}".as_slice()),
    ] {
        let path = archive.join(id);
        fs::create_dir_all(path.join("history.jsonl")).unwrap();
        fs::write(path.join("metadata.json"), metadata).unwrap();
    }
    let rows = storage.archive_entries(&cancel).await.unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].name.as_deref(), Some("kept title"));
    assert_eq!(rows[0].id, "named");
    assert_eq!(read(&archive).unwrap().entries, rows);
    storage.shutdown.shutdown().await.unwrap();
}
