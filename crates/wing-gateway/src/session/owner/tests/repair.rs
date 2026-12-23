use super::*;
use crate::boundary::{event::Event, services::SessionMaintenance, storage::MediaRef};
use crate::session::api::SessionUpdate;

async fn bounded<T>(future: impl Future<Output = T>) -> T {
    tokio::time::timeout(Duration::from_secs(8), future)
        .await
        .unwrap()
}

#[tokio::test]
async fn admitted_archive_keeps_its_wake_cleanup_after_the_request_is_dropped() {
    let f = Fixture::new();
    let sessions = f.sessions();
    f.create(&sessions, "draining-archive").await;
    let mut watch = f.sub(&sessions, "draining-archive", false).await;
    f.send(&sessions, "draining-archive", "accepted", "archive title")
        .await
        .unwrap();
    take(&mut watch, "done").await;
    drop(watch);
    f.store.faults.slow_archive.store(true, Ordering::Relaxed);
    let archive = {
        let sessions = sessions.clone();
        tokio::spawn(async move {
            sessions
                .set_archived("draining-archive", true, &CancellationToken::new())
                .await
        })
    };
    bounded(f.store.faults.entered.notified()).await;
    archive.abort();
    assert!(archive.await.unwrap_err().is_cancelled());
    let drain = sessions.drain_archives();
    tokio::pin!(drain);
    assert!(futures_util::poll!(&mut drain).is_pending());
    assert_eq!(
        sessions
            .set_archived("draining-archive", false, &f.cancel)
            .await
            .unwrap_err()
            .kind,
        ErrorKind::Unavailable
    );
    f.store.faults.release.notify_one();
    bounded(drain).await;
    assert!(
        f.wake
            .0
            .lock()
            .unwrap()
            .iter()
            .any(|(kind, value)| kind == "archive" && value == "draining-archive")
    );
    sessions.shutdown().await.unwrap();
}

#[tokio::test]
async fn stale_eviction_candidate_keeps_replacement_owner() {
    let f = Fixture::new();
    let sessions = f.sessions_with_config(
        f.wake.clone(),
        object(json!({"sessions":{"eviction":{"idle_ttl_seconds":0}}})),
    );
    f.create(&sessions, "old-a").await;
    f.create(&sessions, "old-b").await;
    let (first, stale) = {
        let map = sessions.core.live.lock().unwrap();
        let mut values = map.values();
        (
            values.next().unwrap().clone(),
            values.next().unwrap().clone(),
        )
    };
    first.state.lock().unwrap().dirty = true;
    *f.store.faults.slow_save.lock().unwrap() = Some(first.id().into());
    let evicting = {
        let sessions = sessions.clone();
        tokio::spawn(async move { sessions.evict_idle(&CancellationToken::new()).await })
    };
    bounded(f.store.faults.entered.notified()).await;
    assert!(sessions.release(stale.id(), &f.cancel).await.unwrap().0);
    let mut watch = f.sub(&sessions, stale.id(), false).await;
    let replacement = sessions.core.live(stale.id()).unwrap();
    assert!(!Arc::ptr_eq(&stale, &replacement));
    f.store.faults.release.notify_one();
    assert_eq!(bounded(evicting).await.unwrap().unwrap(), [first.id()]);
    assert!(Arc::ptr_eq(
        &sessions.core.live(stale.id()).unwrap(),
        &replacement
    ));
    f.send(&sessions, stale.id(), "still-live", "kept")
        .await
        .unwrap();
    assert_eq!(take(&mut watch, "done").await.request_id, "still-live");
    sessions.shutdown().await.unwrap();
}

#[tokio::test]
async fn interrupt_during_done_write_reports_late_dropped_request() {
    let f = Fixture::new();
    let sessions = f.sessions();
    f.create(&sessions, "late").await;
    let mut watch = f.sub(&sessions, "late", false).await;
    *f.store.faults.slow_append.lock().unwrap() = Some("turn_result".into());
    f.send(&sessions, "late", "running", "first").await.unwrap();
    bounded(f.store.faults.entered.notified()).await;
    f.send(&sessions, "late", "queued", "discarded")
        .await
        .unwrap();
    *f.store.faults.slow_append.lock().unwrap() = Some("done".into());
    f.store.faults.release.notify_one();
    bounded(f.store.faults.entered.notified()).await;
    let interrupting = {
        let sessions = sessions.clone();
        tokio::spawn(async move { sessions.interrupt("late", &CancellationToken::new()).await })
    };
    let live = sessions.core.live("late").unwrap();
    bounded(async {
        while !live.state.lock().unwrap().queue.is_empty() {
            tokio::task::yield_now().await;
        }
    })
    .await;
    f.store.faults.release.notify_one();
    let dropped = take(&mut watch, "user_messages_dropped").await;
    assert_eq!(dropped.fields["origin_request_ids"], json!(["queued"]));
    assert_eq!(take(&mut watch, "done").await.request_id, "running");
    bounded(interrupting).await.unwrap().unwrap();
    assert_eq!(
        sessions.get("late", &f.cancel).await.unwrap()["messages"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    sessions.shutdown().await.unwrap();
}

#[tokio::test]
async fn committed_but_unacknowledged_input_cannot_run_twice_after_restart() {
    let f = Fixture::new();
    let sessions = f.sessions();
    f.create(&sessions, "uncertain").await;
    let mut watch = f.sub(&sessions, "uncertain", false).await;
    f.store
        .faults
        .commit_then_uncertain
        .store(true, Ordering::Relaxed);
    f.send(&sessions, "uncertain", "same-id", "kept on disk")
        .await
        .unwrap();
    assert_eq!(
        take(&mut watch, "turn_result").await.fields["is_error"],
        true
    );
    take(&mut watch, "done").await;
    sessions.shutdown().await.unwrap();
    let resumed = f.sessions();
    let mut watch = f.sub(&resumed, "uncertain", true).await;
    let sync = take(&mut watch, "sync_session").await;
    assert_eq!(sync.fields["messages"][0]["content"], "kept on disk");
    assert_eq!(
        f.send(&resumed, "uncertain", "same-id", "duplicate")
            .await
            .unwrap_err()
            .kind,
        ErrorKind::InvalidInput
    );
    f.send(&resumed, "uncertain", "new-id", "new turn")
        .await
        .unwrap();
    assert_eq!(take(&mut watch, "done").await.request_id, "new-id");
    resumed.shutdown().await.unwrap();
}

#[tokio::test]
async fn terminal_append_failure_reports_error_and_never_wakes_success() {
    let f = Fixture::new();
    let sessions = f.sessions();
    f.create(&sessions, "terminal-failure").await;
    let mut watch = f.sub(&sessions, "terminal-failure", false).await;
    f.store.faults.fail_done.store(true, Ordering::Relaxed);
    f.send(&sessions, "terminal-failure", "terminal", "body")
        .await
        .unwrap();
    let result = take(&mut watch, "turn_result").await;
    assert_eq!(result.fields["subtype"], "error_during_execution");
    assert_eq!(result.fields["is_error"], true);
    assert!(!result.fields.contains_key("result"));
    assert!(
        take(&mut watch, "error").await.fields["message"]
            .as_str()
            .unwrap()
            .contains("done")
    );
    assert_eq!(take(&mut watch, "done").await.uuid, None);
    sessions.shutdown().await.unwrap();
    let original =
        std::fs::read_to_string(f.root.path().join("terminal-failure/history.jsonl")).unwrap();
    let records: Vec<Value> = original
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(
        records
            .iter()
            .filter(|r| r["type"] == "turn_result")
            .count(),
        1
    );
    assert_eq!(records.last().unwrap()["subtype"], "success");
    assert!(!records.iter().any(|r| r["type"] == "done"));
    let wake = f.wake.0.lock().unwrap();
    assert_eq!(wake.len(), 1);
    assert_eq!(wake[0].1["subtype"], "error_during_execution");
}

#[tokio::test]
async fn refresh_keeps_streaming_delta_and_subscribe_deduplicates_persisted_fact() {
    let f = Fixture::new();
    let sessions = f.sessions();
    f.create(&sessions, "watermark").await;
    let mut watch = f.sub(&sessions, "watermark", false).await;
    let live = sessions.core.live("watermark").unwrap();
    let waiting = sessions
        .core
        .projection
        .clone()
        .acquire_many_owned(
            sessions
                .core
                .projection
                .available_permits()
                .try_into()
                .unwrap(),
        )
        .await
        .unwrap();
    let refreshing = {
        let sessions = sessions.clone();
        tokio::spawn(async move {
            sessions
                .rewind(
                    context("watermark", "refresh"),
                    "current",
                    &CancellationToken::new(),
                )
                .await
        })
    };
    bounded(async {
        while live.gate.serial.try_lock().is_ok() {
            tokio::task::yield_now().await;
        }
    })
    .await;
    live.bus
        .publish(
            Audience::Session,
            event(
                "watermark",
                "stream",
                "text",
                object(json!({"content":"arrived during projection"})),
                false,
            ),
        )
        .unwrap();
    assert_eq!(
        take(&mut watch, "text").await.fields["content"],
        "arrived during projection"
    );
    drop(waiting);
    bounded(refreshing).await.unwrap().unwrap();
    let sync = take(&mut watch, "sync_session").await;
    assert_eq!(
        sync.fields["uncommitted"]["content"],
        "arrived during projection"
    );
    let fact = event(
        "watermark",
        "stream",
        "diff_content",
        object(json!({"content":"fact"})),
        true,
    );
    live.persist_event(&fact).await.unwrap();
    sessions
        .rewind(context("watermark", "fact-refresh"), "current", &f.cancel)
        .await
        .unwrap();
    let sync = take(&mut watch, "sync_session").await;
    assert_eq!(sync.fields["events"][0]["uuid"], json!(fact.uuid));
    take(&mut watch, "branch_targets").await;
    let mut replay = f.sub(&sessions, "watermark", true).await;
    let sync = take(&mut replay, "sync_session").await;
    assert_eq!(sync.fields["events"][0]["uuid"], json!(fact.uuid));
    live.bus.publish(Audience::Session, fact).unwrap();
    live.bus
        .publish(
            Audience::Session,
            event(
                "watermark",
                "stream",
                "text",
                object(json!({"content":"next"})),
                false,
            ),
        )
        .unwrap();
    take(&mut replay, "context_stats").await;
    for subscription in [&mut watch, &mut replay] {
        let next: Event = bounded(subscription.events.next()).await.unwrap().unwrap();
        assert_eq!(next.kind, "text");
    }
    sessions.shutdown().await.unwrap();
}

#[tokio::test]
async fn archive_conflict_retains_owner_and_update_rejects_invalid_workspace() {
    let f = Fixture::new();
    let sessions = f.sessions();
    f.create(&sessions, "both").await;
    let archived = f.root.path().join(".archive/both");
    std::fs::create_dir(&archived).unwrap();
    std::fs::copy(
        f.root.path().join("both/metadata.json"),
        archived.join("metadata.json"),
    )
    .unwrap();
    for desired in [false, true] {
        assert_eq!(
            sessions
                .set_archived("both", desired, &f.cancel)
                .await
                .unwrap_err()
                .kind,
            ErrorKind::Conflict
        );
    }
    let update_workspace = |path: String| {
        sessions.update(
            context("both", "workspace"),
            SessionUpdate {
                workspace: Some(path),
                ..Default::default()
            },
            &f.cancel,
        )
    };
    let invalid = f.root.path().join("missing");
    assert_eq!(
        update_workspace(invalid.display().to_string())
            .await
            .unwrap_err()
            .kind,
        ErrorKind::InvalidInput
    );
    let metadata_path = f.root.path().join("both/metadata.json");
    assert_eq!(
        update_workspace(metadata_path.display().to_string())
            .await
            .unwrap_err()
            .kind,
        ErrorKind::InvalidInput
    );
    let directory = f.root.path().join("both/..");
    update_workspace(directory.display().to_string())
        .await
        .unwrap();
    let live = sessions.core.live("both").unwrap();
    assert_eq!(
        live.state.lock().unwrap().settings.workspace.as_deref(),
        Some(f.root.path())
    );
    let id = "d".repeat(64);
    live.files
        .write_media(&id, Bytes::from_static(b"fixture"), &f.cancel)
        .await
        .unwrap();
    let mut message = input("both", "bad-media", "body");
    message.media = vec![MediaRef {
        id,
        mime: "image/png".into(),
        bytes: 1,
        width: -1,
        height: 1,
        name: None,
    }];
    assert_eq!(
        sessions.post(message, &f.cancel).await.unwrap_err().kind,
        ErrorKind::InvalidInput
    );
    assert!(!f.root.path().join("both/history.jsonl").exists());
    sessions.shutdown().await.unwrap();
}

#[tokio::test]
async fn removed_model_id_keeps_recorded_provider_and_model() {
    let f = Fixture::new();
    let sessions = f.sessions();
    f.create(&sessions, "model").await;
    sessions.shutdown().await.unwrap();
    let path = f.root.path().join("model/metadata.json");
    let mut meta = read_json(&path).await.unwrap().unwrap();
    meta.extend(object(json!({"session_name":"Recorded","model_id":"removed","model_name":"recorded-call-name","provider_name":"recorded-provider"})));
    save_json(&path, meta).await.unwrap();
    let restarted = f.sessions();
    let cold = restarted
        .list_row("model", &f.cancel)
        .await
        .unwrap()
        .unwrap();
    assert!(cold.fields["model_id"].is_null());
    assert_eq!(cold.fields["model_name"], "recorded-call-name");
    let _watch = f.sub(&restarted, "model", false).await;
    let live = restarted.core.live("model").unwrap();
    let runtime = live
        .control
        .lock()
        .unwrap()
        .request_snapshot()
        .unwrap()
        .model;
    assert_eq!(runtime.provider_name, "recorded-provider");
    assert_eq!(runtime.model_name, "recorded-call-name");
    assert_eq!(runtime.model_id, None);
    restarted.shutdown().await.unwrap();
}
