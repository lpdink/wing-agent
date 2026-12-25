use super::*;
use crate::boundary::{
    event::Event, message::MessageSender, services::SessionMaintenance, storage::MediaRef,
};
use crate::session::api::SessionUpdate;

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
    let acknowledgement = take(&mut watch, "interrupted").await;
    assert_ne!(acknowledgement.request_id, "running");
    assert_ne!(acknowledgement.request_id, "queued");
    assert_eq!(
        acknowledgement.fields["dropped_request_ids"],
        json!(["queued"])
    );
    assert!(acknowledgement.uuid.is_some());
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
async fn unconfirmed_physical_tail_is_excluded_after_reopen() {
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
    assert_eq!(sync.fields["messages"], json!([]));
    assert!(
        f.root
            .path()
            .join("uncertain/owner_history_uncertain")
            .exists()
    );
    let active = resumed.core.live("uncertain").unwrap();
    assert!(
        active
            .log
            .records(f.cancel.child_token())
            .await
            .unwrap()
            .next()
            .await
            .is_none()
    );
    assert_eq!(
        f.send(&resumed, "uncertain", "same-id", "unproven")
            .await
            .unwrap_err()
            .kind,
        ErrorKind::WriteUncertain
    );
    resumed.shutdown().await.unwrap();
}

#[tokio::test]
async fn terminal_append_failure_keeps_confirmed_turn_and_suppresses_wake_in_both_failure_classes()
{
    for uncertain in [false, true] {
        let f = Fixture::new();
        let sessions = f.sessions();
        let sid = "terminal-failure";
        f.create(&sessions, sid).await;
        let mut watch = f.sub(&sessions, sid, false).await;
        let mut second = f.sub(&sessions, sid, false).await;
        if uncertain {
            f.store.faults.unknown_done.store(true, Ordering::Relaxed);
        } else {
            f.store.faults.fail_done.store(true, Ordering::Relaxed);
        }
        f.send(&sessions, sid, "terminal", "body").await.unwrap();
        for subscriber in [&mut watch, &mut second] {
            let result = take(subscriber, "turn_result").await;
            assert_eq!(result.fields["subtype"], "error_during_execution");
            assert_eq!(result.fields["is_error"], true);
            assert!(
                result.fields["result"]
                    .as_str()
                    .unwrap()
                    .contains("could not commit session done")
            );
            assert!(result.uuid.is_none());
            let diagnostic = take(subscriber, "error").await;
            assert_eq!(result.fields["result"], diagnostic.fields["message"]);
            assert_eq!(diagnostic.uuid, None);
            assert_eq!(take(subscriber, "done").await.uuid, None);
        }
        let hot = sessions.status(sid, &f.cancel).await.unwrap();
        assert_eq!(
            hot.last_turn_subtype.as_deref(),
            Some("error_during_execution")
        );
        let get = sessions.get(sid, &f.cancel).await.unwrap();
        assert_eq!(get["messages"][1]["turn_result"]["is_error"], false);
        sessions.shutdown().await.unwrap();
        let disk = f.root.path().join(sid);
        let original = std::fs::read_to_string(disk.join("history.jsonl")).unwrap();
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
        let committed = records.last().unwrap();
        assert_eq!(committed["type"], "turn_result");
        assert_eq!(committed["subtype"], "success");
        assert!(committed["uuid"].as_str().is_some_and(|id| !id.is_empty()));
        assert!(!records.iter().any(|r| r["type"] == "done"));
        assert_eq!(disk.join("owner_history_uncertain").exists(), uncertain);
        {
            let wake = f.wake.0.lock().unwrap();
            assert!(wake.is_empty(), "unconfirmed done entered Wake: {wake:?}");
        }
        let metadata = disk.join("metadata.json");
        let mut record: Document =
            serde_json::from_slice(&std::fs::read(&metadata).unwrap()).unwrap();
        record.shift_remove("last_turn_end");
        record.shift_remove("last_turn_subtype");
        std::fs::write(&metadata, serde_json::to_vec(&record).unwrap()).unwrap();
        let cold = f.sessions();
        let mut replay = f.sub(&cold, sid, true).await;
        let sync = take(&mut replay, "sync_session").await;
        assert_eq!(sync.fields["messages"], get["messages"]);
        assert_eq!(
            cold.status(sid, &f.cancel).await.unwrap().last_turn_end,
            hot.last_turn_end
        );
        assert_eq!(
            cold.status(sid, &f.cancel).await.unwrap().last_turn_subtype,
            hot.last_turn_subtype
        );
        cold.shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn refresh_keeps_streaming_delta_and_subscribe_deduplicates_persisted_fact() {
    let f = Fixture::new();
    let sessions = f.sessions();
    f.create(&sessions, "watermark").await;
    let mut watch = f.sub(&sessions, "watermark", false).await;
    let live = sessions.core.live("watermark").unwrap();
    take(&mut watch, "context_stats").await;
    let delta = |text| {
        event(
            "watermark",
            "stream",
            "text",
            object(json!({"content":text})),
            false,
        )
    };
    live.bus
        .publish(Audience::Session, delta("before cut"))
        .unwrap();
    assert_eq!(
        take(&mut watch, "text").await.fields["content"],
        "before cut"
    );
    sessions
        .rewind(context("watermark", "refresh"), "current", &f.cancel)
        .await
        .unwrap();
    for text in ["after-1", "after-2", "after-3", "after-4"] {
        live.bus.publish(Audience::Session, delta(text)).unwrap();
    }
    for kind in ["context_stats", "sync_session", "branch_targets"] {
        let next = bounded(watch.events.next()).await.unwrap().unwrap();
        assert_eq!(next.kind, kind);
        assert_eq!(next.request_id, "refresh");
        if kind == "sync_session" {
            assert_eq!(next.fields["uncommitted"]["content"], "before cut");
        }
    }
    for text in ["after-1", "after-2", "after-3", "after-4"] {
        let next = bounded(watch.events.next()).await.unwrap().unwrap();
        assert_eq!(next.kind, "text");
        assert_eq!(next.fields["content"], text);
    }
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
        .port
        .request_snapshot()
        .unwrap()
        .model;
    assert_eq!(runtime.provider_name, "recorded-provider");
    assert_eq!(runtime.model_name, "recorded-call-name");
    assert_eq!(runtime.model_id, None);
    restarted.shutdown().await.unwrap();
}

#[tokio::test]
async fn reset_replays_pending_and_orders_the_next_attempt() {
    let f = Fixture::new();
    let sessions = f.sessions();
    f.create(&sessions, "reset").await;
    let mut watch = f.sub(&sessions, "reset", false).await;
    f.send(&sessions, "reset", "asking", "ask").await.unwrap();
    take(&mut watch, "ask").await;
    f.send(&sessions, "reset", "queued", "pending")
        .await
        .unwrap();
    let live = sessions.core.live("reset").unwrap();
    for (kind, fields) in [
        ("text", object(json!({"content":"obsolete"}))),
        (
            "tool_call_stream",
            object(json!({"tool_call_id":"draft","tool_name":"Write","args_fragment":"obsolete"})),
        ),
        ("session_history_refreshed", Document::new()),
        ("text", object(json!({"content":"new attempt"}))),
    ] {
        live.bus
            .publish(
                Audience::Session,
                event("reset", "asking", kind, fields, false),
            )
            .unwrap();
    }
    let refresh = take(&mut watch, "session_history_refreshed").await;
    assert_eq!(refresh.request_id, "asking");
    assert_eq!(
        refresh.fields["pending_user_messages"][0]["origin_request_id"],
        "queued"
    );
    assert!(!refresh.fields.contains_key("uncommitted"));
    assert_eq!(refresh.fields["uncommitted_tools"], json!([]));
    assert_eq!(
        take(&mut watch, "text").await.fields["content"],
        "new attempt"
    );
    sessions.interrupt("reset", &f.cancel).await.unwrap();
    sessions.shutdown().await.unwrap();
}

#[tokio::test]
async fn owner_admission_checks_precede_side_effects_and_idle_interrupt_is_ordered() {
    let f = Fixture::new();
    let sessions = f.sessions();
    let id = "admission";
    let unknown = format!("{}ท้าย", "x".repeat(128));
    let rejected = sessions
        .create(
            CreateSession {
                session_id: Some("unsupported-backend".into()),
                backend: Some(unknown.clone()),
                ..Default::default()
            },
            &f.cancel,
        )
        .await
        .err()
        .expect("unsupported backend must return an error");
    assert_eq!(rejected.kind, ErrorKind::InvalidInput);
    assert!(rejected.to_string().contains(&unknown));
    for request in [
        CreateSession {
            session_id: Some("/invalid".into()),
            ..Default::default()
        },
        CreateSession {
            session_id: Some(id.into()),
            parent_session_id: Some(id.into()),
            ..Default::default()
        },
        CreateSession {
            session_id: Some(id.into()),
            backend: Some("unknown".into()),
            ..Default::default()
        },
    ] {
        assert_eq!(
            sessions
                .create(request, &f.cancel)
                .await
                .err()
                .unwrap()
                .kind,
            ErrorKind::InvalidInput
        );
    }
    f.create(&sessions, id).await;
    let adopted = sessions
        .create(
            CreateSession {
                session_id: Some(id.into()),
                agent: Some(crate::boundary::config::AgentOverrides {
                    model_id: Some("probe/alternative".into()),
                    ..Default::default()
                }),
                tags: vec!["adopted".into()],
                ..Default::default()
            },
            &f.cancel,
        )
        .await
        .unwrap();
    assert_eq!(adopted.session_id, id);
    assert_eq!(f.factory.opens.load(Ordering::Relaxed), 1);
    let mut watch = f.sub(&sessions, id, false).await;
    let stop = f.cancel.child_token();
    stop.cancel();
    assert_eq!(
        sessions
            .post(input(id, "cancel", "input"), &stop)
            .await
            .unwrap_err()
            .kind,
        ErrorKind::Cancelled
    );
    assert_eq!(
        f.send(&sessions, id, "empty", "  ").await.unwrap_err().kind,
        ErrorKind::InvalidInput
    );
    let mut bad = input(id, "invalid-media", "test");
    bad.media.push(MediaRef {
        id: "invalid".into(),
        mime: "image/png".into(),
        bytes: 0,
        width: 0,
        height: 0,
        name: None,
    });
    assert_eq!(
        sessions.post(bad, &f.cancel).await.unwrap_err().kind,
        ErrorKind::InvalidInput
    );
    let mut absent = input(id, "missing-media", "test");
    absent.media.push(MediaRef {
        id: "1".repeat(64),
        mime: "image/png".into(),
        bytes: 0,
        width: 0,
        height: 0,
        name: None,
    });
    assert_eq!(
        sessions.post(absent, &f.cancel).await.unwrap_err().kind,
        ErrorKind::InvalidInput
    );
    sessions.interrupt(id, &f.cancel).await.unwrap();
    assert_eq!(
        take(&mut watch, "interrupted").await.fields["dropped_request_ids"],
        json!([])
    );
    let live = sessions.core.live(id).unwrap();
    let result = live.bus.publish(
        Audience::Session,
        event(id, "invalid", "done", Document::new(), false),
    );
    assert_eq!(result.unwrap_err().kind, ErrorKind::Internal);
    drop(watch);
    assert!(sessions.release(id, &f.cancel).await.unwrap().0);
    use crate::boundary::session::SessionAccess;
    let cold = sessions.resources(id, &f.cancel).await.unwrap();
    assert_eq!(cold.session_id, id);
    assert!(sessions.core.live(id).is_none());
    assert_eq!(
        WakeSessions::state(sessions.as_ref(), id, &f.cancel)
            .await
            .unwrap(),
        WakeSessionState::Live {
            will_run_again: false
        }
    );
    assert_eq!(
        WakeSessions::state(sessions.as_ref(), "nonexistent", &f.cancel)
            .await
            .unwrap(),
        WakeSessionState::Missing
    );
    let mut bad_origin = input(id, "bad-origin", "text");
    bad_origin.origin_session_id = Some("/invalid".into());
    assert_eq!(
        sessions.post(bad_origin, &f.cancel).await.unwrap_err().kind,
        ErrorKind::InvalidInput
    );
    let mut reply = input(id, "cold-ask", "");
    reply.tool_call_id = Some("stale".into());
    assert_eq!(
        sessions.post(reply, &f.cancel).await.unwrap_err().kind,
        ErrorKind::InvalidInput
    );
    assert!(
        sessions.set_archived(id, true, &f.cancel).await.unwrap()["changed"]
            .as_bool()
            .unwrap()
    );
    assert_eq!(
        f.send(&sessions, id, "archived", "blocked")
            .await
            .unwrap_err()
            .kind,
        ErrorKind::SessionArchived
    );
    assert_eq!(
        sessions
            .create(
                CreateSession {
                    session_id: Some(id.into()),
                    ..Default::default()
                },
                &f.cancel
            )
            .await
            .err()
            .unwrap()
            .kind,
        ErrorKind::SessionArchived
    );
    assert_eq!(
        WakeSessions::state(sessions.as_ref(), id, &f.cancel)
            .await
            .unwrap(),
        WakeSessionState::Archived
    );
    let agent_owned = input("agent", "source", "from peer");
    f.create(&sessions, "agent").await;
    let mut watch = f.sub(&sessions, "agent", false).await;
    sessions
        .post(
            InboundMessage {
                origin_session_id: Some("peer".into()),
                ..agent_owned
            },
            &f.cancel,
        )
        .await
        .unwrap();
    assert_eq!(
        take(&mut watch, "user_message_queued").await.fields["sender"],
        "agent"
    );
    take(&mut watch, "done").await;
    sessions.shutdown().await.unwrap();
    assert_eq!(
        f.send(&sessions, "another", "blocked", "shutdown")
            .await
            .unwrap_err()
            .kind,
        ErrorKind::Unavailable
    );
}

#[tokio::test]
async fn metadata_unknown_admission_never_replaces_existing_metadata() {
    let f = Fixture::new();
    let sessions = f.sessions();
    let id = "metadata-fence";
    f.create(&sessions, id).await;
    let live = sessions.core.live(id).unwrap();
    let token = &f.cancel;
    let aux = object(json!({"value":1}));
    live.log
        .write_aux("other", aux.clone(), token)
        .await
        .unwrap();
    assert_eq!(
        live.log.read_aux("other", token).await.unwrap(),
        Some(aux.into())
    );
    live.log.delete_aux("other", token).await.unwrap();
    assert!(live.log.read_aux("other", token).await.unwrap().is_none());
    assert_eq!(
        live.log
            .delete_aux("owner_history_uncertain", token)
            .await
            .unwrap_err()
            .kind,
        ErrorKind::InvalidInput
    );
    live.log.append(vec![], token).await.unwrap();
    assert_eq!(
        live.log
            .append(vec![object(json!({"role":"user"}))], token)
            .await
            .unwrap_err()
            .kind,
        ErrorKind::Internal
    );
    f.store.faults.uncertain_save.store(true, Ordering::Relaxed);
    assert_eq!(
        f.send(&sessions, id, "ambiguous", "committed name")
            .await
            .unwrap_err()
            .kind,
        ErrorKind::WriteUncertain
    );
    assert_eq!(
        live.save(Document::new()).await.unwrap_err().kind,
        ErrorKind::WriteUncertain
    );
    assert_eq!(
        live.log
            .write_aux("other", Document::new(), token)
            .await
            .unwrap_err()
            .kind,
        ErrorKind::WriteUncertain
    );
    assert_eq!(
        live.log.delete_aux("other", token).await.unwrap_err().kind,
        ErrorKind::WriteUncertain
    );
    assert_eq!(
        sessions.release(id, token).await.unwrap_err().kind,
        ErrorKind::WriteUncertain
    );
    assert_eq!(
        sessions.shutdown().await.unwrap_err().kind,
        ErrorKind::WriteUncertain
    );
    let resumed = f.sessions();
    let _watch = f.sub(&resumed, id, true).await;
    assert_eq!(
        f.send(&resumed, id, "new-id", "new name")
            .await
            .unwrap_err()
            .kind,
        ErrorKind::WriteUncertain
    );
    let meta = read_json(&f.root.path().join(id).join("metadata.json"))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(meta["session_name"], "committed name");
    assert_eq!(
        resumed.shutdown().await.unwrap_err().kind,
        ErrorKind::WriteUncertain
    );
}

#[tokio::test]
async fn failed_recovery_marker_blocks_reopening_same_owner_process() {
    let f = Fixture::new();
    let sessions = f.sessions();
    f.create(&sessions, "volatile").await;
    let mut watch = f.sub(&sessions, "volatile", false).await;
    f.store.faults.fail_append.store(true, Ordering::Relaxed);
    f.store.faults.fail_aux.store(true, Ordering::Relaxed);
    f.send(&sessions, "volatile", "unknown", "body")
        .await
        .unwrap();
    assert_eq!(
        take(&mut watch, "turn_result").await.fields["is_error"],
        true
    );
    take(&mut watch, "done").await;
    drop(watch);
    assert_eq!(
        sessions
            .release("volatile", &f.cancel)
            .await
            .unwrap_err()
            .kind,
        ErrorKind::WriteUncertain
    );
    assert_eq!(
        f.send(&sessions, "volatile", "retry", "still fenced")
            .await
            .unwrap_err()
            .kind,
        ErrorKind::WriteUncertain
    );
    assert_eq!(
        sessions.shutdown().await.unwrap_err().kind,
        ErrorKind::WriteUncertain
    );
}

#[tokio::test]
async fn late_uncertain_terminal_or_metadata_resolves_queued_input_and_refreshes() {
    for metadata in [false, true] {
        let f = Fixture::new();
        let sessions = f.sessions();
        let sid = "late-fence";
        f.create(&sessions, sid).await;
        let mut first = f.sub(&sessions, sid, false).await;
        let mut second = f.sub(&sessions, sid, false).await;
        *f.store.faults.slow_append.lock().unwrap() = Some("turn_result".into());
        f.send(&sessions, sid, "first", "body").await.unwrap();
        bounded(f.store.faults.entered.notified()).await;
        f.send(&sessions, sid, "queued", "must be dropped")
            .await
            .unwrap();
        if metadata {
            f.store.faults.uncertain_save.store(true, Ordering::Relaxed);
        } else {
            f.store.faults.unknown_done.store(true, Ordering::Relaxed);
        }
        f.store.faults.release.notify_one();
        for watch in [&mut first, &mut second] {
            assert_eq!(
                take(watch, "user_messages_dropped").await.fields["origin_request_ids"],
                json!(["queued"])
            );
            let done = take(watch, "done").await;
            assert_eq!(done.uuid.is_some(), metadata);
            let sync = take(watch, "session_history_refreshed").await;
            assert_eq!(sync.fields["pending_user_messages"], json!([]));
            assert_eq!(sync.fields["status"], "idle");
        }
        drop(first);
        drop(second);
        let released = sessions.release(sid, &f.cancel).await;
        if metadata {
            assert_eq!(released.unwrap_err().kind, ErrorKind::WriteUncertain);
            assert_eq!(
                sessions.shutdown().await.unwrap_err().kind,
                ErrorKind::WriteUncertain
            );
        } else {
            assert!(released.unwrap().0);
            sessions.shutdown().await.unwrap();
        }
    }
}

#[tokio::test]
async fn refresh_shares_a_complete_cut_with_large_pending_across_old_subscribers() {
    let f = Fixture::new();
    let sessions = f.sessions();
    let sid = "large-refresh";
    f.create(&sessions, sid).await;
    let mut all = f.sub(&sessions, sid, false).await;
    let mut watches = Vec::new();
    for client in ["one", "two"] {
        watches.push(
            sessions
                .subscribe(
                    SessionSubscription {
                        session_id: sid.into(),
                        client_id: client.into(),
                        replay: false,
                        kinds: Some(
                            ["session_history_refreshed".to_owned()]
                                .into_iter()
                                .collect(),
                        ),
                    },
                    f.cancel.child_token(),
                )
                .await
                .unwrap(),
        );
    }
    f.send(&sessions, sid, "asking", "ask").await.unwrap();
    take(&mut all, "ask").await;
    let data = "x".repeat(3 * 1024 * 1024);
    let inputs: Vec<_> = (0..6)
        .map(|i| (format!("pending-{i}"), format!("{i} {data} ✓")))
        .collect();
    for (request, content) in &inputs {
        f.send(&sessions, sid, request, content).await.unwrap();
    }
    let mut current = f.sub(&sessions, sid, false).await;
    take(&mut current, "context_stats").await;
    let live = sessions.core.live(sid).unwrap();
    live.bus
        .publish(
            Audience::Session,
            event(
                sid,
                "asking",
                "session_history_refreshed",
                Document::new(),
                false,
            ),
        )
        .unwrap();
    take(&mut current, "session_history_refreshed").await;
    sessions
        .rewind(context(sid, "current-cut"), "current", &f.cancel)
        .await
        .unwrap();
    live.bus
        .publish(
            Audience::Session,
            event(
                sid,
                "asking",
                "text",
                object(json!({"content":"live after cut"})),
                false,
            ),
        )
        .unwrap();
    let assert_pending = |refresh: &Event| {
        let pending = refresh.fields["pending_user_messages"].as_array().unwrap();
        assert_eq!(pending.len(), inputs.len());
        for (item, (request, content)) in pending.iter().zip(&inputs) {
            assert_eq!(item["origin_request_id"], request.as_str());
            assert!(item["content"].as_str() == Some(content));
        }
    };
    for watch in &mut watches {
        let refresh = take(watch, "session_history_refreshed").await;
        assert!(refresh.fields["agent"].is_object());
        assert_eq!(refresh.fields["name"], "ask");
        assert_pending(&refresh);
    }
    for kind in ["context_stats", "sync_session", "branch_targets", "text"] {
        let frame = bounded(current.events.next()).await.unwrap().unwrap();
        assert_eq!(frame.kind, kind);
        if kind == "sync_session" {
            assert_eq!(frame.request_id, "current-cut");
            assert_pending(&frame);
        }
        if kind == "text" {
            assert_eq!(frame.fields["content"], "live after cut");
        }
    }
    drop(watches);
    drop(all);
    sessions.shutdown().await.unwrap();
    let mut dropped = Vec::new();
    while let Some(frame) = bounded(current.events.next()).await {
        let frame = frame.unwrap();
        if frame.kind == "user_messages_dropped" {
            dropped.extend(
                frame.fields["origin_request_ids"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .cloned(),
            );
        }
    }
    assert_eq!(
        dropped,
        inputs.iter().map(|(id, _)| json!(id)).collect::<Vec<_>>()
    );
}

#[tokio::test]
async fn interrupt_settles_the_claimed_turn_before_releasing_later_input() {
    let f = Fixture::new();
    let sessions = f.sessions();
    let id = "turn-identity";
    f.create(&sessions, id).await;
    let mut watch = f.sub(&sessions, id, false).await;
    *f.store.faults.slow_append.lock().unwrap() = Some("turn_result".into());
    f.send(&sessions, id, "first", "before ask").await.unwrap();
    bounded(f.store.faults.entered.notified()).await;
    let live = sessions.core.live(id).unwrap();
    let previous = live
        .state
        .lock()
        .unwrap()
        .active
        .as_ref()
        .unwrap()
        .finished
        .clone();
    f.send(&sessions, id, "second", "ask").await.unwrap();
    f.store.faults.release.notify_one();
    assert_eq!(take(&mut watch, "done").await.request_id, "first");
    assert_eq!(take(&mut watch, "ask").await.request_id, "second");
    bounded(previous.cancelled()).await;
    let running = live
        .state
        .lock()
        .unwrap()
        .active
        .as_ref()
        .unwrap()
        .finished
        .clone();
    *f.store.faults.slow_append.lock().unwrap() = Some("ask_settled".into());
    let interrupt = tokio::spawn({
        let sessions = sessions.clone();
        let cancel = f.cancel.child_token();
        async move { sessions.interrupt(id, &cancel).await }
    });
    bounded(f.store.faults.entered.notified()).await;
    assert!(!running.is_cancelled());
    assert!(!interrupt.is_finished());
    f.send(&sessions, id, "after", "new input after interrupt")
        .await
        .unwrap();
    f.store.faults.release.notify_one();
    assert_eq!(take(&mut watch, "ask_settled").await.request_id, "second");
    let interrupted = take(&mut watch, "interrupted").await;
    assert_ne!(interrupted.request_id, "second");
    assert_eq!(interrupted.fields["dropped_request_ids"], json!([]));
    bounded(interrupt).await.unwrap().unwrap();
    assert!(running.is_cancelled());
    assert_eq!(take(&mut watch, "done").await.request_id, "after");
    sessions.shutdown().await.unwrap();
}

#[tokio::test]
async fn definite_interruption_report_failure_is_visible_and_leaves_writes_available() {
    let f = Fixture::new();
    let sessions = f.sessions();
    let id = "interrupt-report";
    f.create(&sessions, id).await;
    let mut watch = f.sub(&sessions, id, false).await;
    f.send(&sessions, id, "first", "successful").await.unwrap();
    take(&mut watch, "done").await;
    let old = sessions.status(id, &f.cancel).await.unwrap().last_turn_end;
    f.send(&sessions, id, "interrupted", "ask").await.unwrap();
    take(&mut watch, "ask").await;
    f.store
        .faults
        .fail_interrupted
        .store(true, Ordering::Relaxed);
    sessions.interrupt(id, &f.cancel).await.unwrap();
    let diagnostic = take(&mut watch, "error").await;
    assert!(
        diagnostic.fields["message"]
            .as_str()
            .unwrap()
            .contains("could not commit interruption")
    );
    let interrupted = take(&mut watch, "interrupted").await;
    assert!(interrupted.uuid.is_none());
    assert_eq!(
        sessions.status(id, &f.cancel).await.unwrap().last_turn_end,
        old
    );
    f.send(&sessions, id, "next", "continues").await.unwrap();
    assert_eq!(take(&mut watch, "done").await.request_id, "next");
    sessions.shutdown().await.unwrap();
}

#[derive(Default)]
struct BlockingAskWake {
    entered: Notify,
    done_entered: Notify,
    release: Notify,
    release_ask: Notify,
    order: Mutex<Vec<(String, Option<ErrorKind>)>>,
}

#[async_trait]
impl WakeEvents for BlockingAskWake {
    async fn accept(&self, signal: WakeSignal, cancel: &CancellationToken) -> Result<()> {
        match signal {
            WakeSignal::Ask(event) => {
                let call = event.fields["tool_call_id"].as_str().unwrap();
                if call == "first" {
                    self.entered.notify_one();
                    tokio::select! {
                        () = cancel.cancelled() => return Err(error(ErrorKind::Cancelled, "Ask cancelled")),
                        () = self.release_ask.notified() => {},
                    }
                }
                self.order.lock().unwrap().push((call.into(), None));
            }
            WakeSignal::TurnResult(_) => {
                self.done_entered.notify_one();
                self.release.notified().await;
            }
        }
        Ok(())
    }

    async fn cancel_for_session(&self, _: &str, _: &CancellationToken) -> Result<usize> {
        Ok(0)
    }
}

impl crate::session::WakeRejection for BlockingAskWake {
    fn rejected_ask(&self, event: &Event, kind: ErrorKind) -> Result<()> {
        assert_eq!(event.session_id.as_deref(), Some("wake-intent"));
        self.order.lock().unwrap().push((
            event.fields["tool_call_id"].as_str().unwrap().into(),
            Some(kind),
        ));
        Ok(())
    }
}

#[tokio::test]
async fn wake_handoff_drains_ordered_asks_past_old_capacity_and_reports_closed_receiver() {
    let f = Fixture::new();
    let wake = Arc::new(BlockingAskWake::default());
    let owner = f.sessions_with_wake(wake.clone());
    owner.install_wake_rejection(wake.clone()).unwrap();
    assert_eq!(
        owner.install_wake_rejection(wake.clone()).unwrap_err().kind,
        ErrorKind::Conflict
    );
    let id = "wake-intent";
    f.create(&owner, id).await;
    let live = owner.core.live(id).unwrap();
    let ask = |call: &str| {
        live.bus.publish(
            Audience::Session,
            event(
                id,
                "ask",
                "ask",
                object(json!({"tool_call_id":call})),
                false,
            ),
        )
    };
    ask("first").unwrap();
    bounded(wake.entered.notified()).await;
    for n in 0..40 {
        ask(&n.to_string()).unwrap();
    }
    assert!(wake.order.lock().unwrap().is_empty());
    let mut watch = f.sub(&owner, id, false).await;
    f.send(&owner, id, "ordinary", "ok").await.unwrap();
    assert_eq!(take(&mut watch, "done").await.request_id, "ordinary");
    assert_eq!(
        owner.status(id, &f.cancel).await.unwrap().status,
        SessionStatus::Idle
    );
    assert_eq!(
        WakeSessions::state(owner.as_ref(), id, &f.cancel)
            .await
            .unwrap(),
        WakeSessionState::Live {
            will_run_again: true
        }
    );
    wake.release_ask.notify_one();
    bounded(wake.done_entered.notified()).await;
    assert_eq!(
        *wake.order.lock().unwrap(),
        std::iter::once("first".into())
            .chain((0..40).map(|n| n.to_string()))
            .map(|call| (call, None))
            .collect::<Vec<_>>()
    );
    ask("after-loss").unwrap();
    wake.release.notify_one();
    live.wake_stop.cancel();
    let worker = live.wake_worker.lock().unwrap().take().unwrap();
    bounded(worker).await.unwrap().unwrap();
    assert_eq!(ask("closed").unwrap_err().kind, ErrorKind::Unavailable);
    {
        let order = wake.order.lock().unwrap();
        assert_eq!(order.len(), 43);
        assert_eq!(order[41], ("after-loss".into(), None));
        assert_eq!(order[42], ("closed".into(), Some(ErrorKind::Unavailable)));
    }
    assert!(!live.state.lock().unwrap().asks.contains("closed"));
    owner.shutdown().await.unwrap();
}

#[tokio::test]
async fn stalled_terminal_interrupt_acknowledges_dropped_input_and_keeps_later_turn() {
    let f = Fixture::new();
    let sessions = f.sessions();
    let id = "stalled-interrupt";
    f.create(&sessions, id).await;
    let mut watch = f.sub(&sessions, id, false).await;
    let mut observer = f.sub(&sessions, id, false).await;
    *f.store.faults.slow_append.lock().unwrap() = Some("turn_result".into());
    f.send(&sessions, id, "running", "first").await.unwrap();
    bounded(f.store.faults.entered.notified()).await;
    f.send(&sessions, id, "drop", "queued").await.unwrap();
    let (first, second) = tokio::time::timeout(Duration::from_secs(22), async {
        tokio::join!(
            sessions.interrupt(id, &f.cancel),
            sessions.interrupt(id, &f.cancel)
        )
    })
    .await
    .unwrap();
    first.unwrap();
    second.unwrap();
    assert_eq!(take(&mut watch, "notice").await.fields["level"], "error");
    let ack = take(&mut watch, "interrupted").await;
    assert_eq!(ack.fields["dropped_request_ids"], json!(["drop"]));
    assert_eq!(ack.uuid, None);
    assert_ne!(ack.request_id, "running");
    assert_ne!(ack.request_id, "drop");
    let observed = take(&mut observer, "interrupted").await;
    assert_eq!(observed.request_id, ack.request_id);
    assert_eq!(observed.uuid, None);
    assert_eq!(observed.fields, ack.fields);
    f.send(&sessions, id, "survives", "after timeout")
        .await
        .unwrap();
    let live = sessions.core.live(id).unwrap();
    {
        let state = live.state.lock().unwrap();
        assert_eq!(state.active.as_ref().unwrap().request, "running");
        assert_eq!(state.queue[0].context.request_id, "survives");
    }
    f.store.faults.release.notify_one();
    bounded(async {
        let mut running_terminals = Vec::new();
        loop {
            let event = watch.events.next().await.unwrap().unwrap();
            assert_ne!(event.kind, "interrupted");
            if event.request_id == "running"
                && matches!(event.kind.as_str(), "turn_result" | "done")
            {
                running_terminals.push(event.kind.clone());
            }
            if event.kind == "done" && event.request_id == "survives" {
                break;
            }
        }
        assert_eq!(running_terminals, ["turn_result", "done"]);
    })
    .await;
    let entry = f.store.resolve(id, &f.cancel).await.unwrap().unwrap();
    let log = f.store.open_log(&entry, &f.cancel).await.unwrap();
    let mut records = log.records(f.cancel.child_token()).await.unwrap();
    let mut persisted = Vec::new();
    while let Some(row) = records.next().await {
        let row = row.unwrap();
        if str_field(&row, "type") == Some("interrupted") {
            persisted.push(row);
        }
    }
    assert_eq!(persisted.len(), 1);
    assert_eq!(persisted[0]["request_id"], ack.request_id);
    assert!(persisted[0]["uuid"].is_string());
    assert_eq!(persisted[0]["dropped_request_ids"], json!(["drop"]));
    sessions.shutdown().await.unwrap();
    assert!(
        f.send(&sessions, id, "after-close", "closed")
            .await
            .is_err()
    );
}

#[tokio::test]
async fn real_ws_long_plain_and_escaped_messages_keep_two_timely_subscriptions() {
    use super::composed::wire::{ADMIN, Gateway, frame};
    let f = Fixture::new();
    let owner = f.sessions();
    f.create(&owner, "long-text").await;
    f.create(&owner, "other-text").await;
    let gateway = Gateway::start(&owner).await;
    let mut main = gateway.connect("main", ADMIN).await.unwrap();
    let mut other = gateway.connect("other", ADMIN).await.unwrap();
    let kinds = json!([
        "delivered",
        "user_message_queued",
        "user_message_committed",
        "done"
    ]);
    for (peer, client, sid) in [
        (&mut main, "main", "long-text"),
        (&mut other, "other", "other-text"),
    ] {
        frame(peer, "connected").await;
        gateway.bind(client, sid, false, kinds.clone()).await;
        frame(peer, "session_init").await;
        frame(peer, "context_stats").await;
    }
    let plain = "中".repeat(1024 * 1024);
    let escaped = "\"\\\n\u{1}".repeat(512 * 1024);
    for (rid, body) in [("plain", plain), ("escaped", escaped)] {
        let status = gateway
            .post(
                "send",
                json!({"session_id":"long-text","request_id":rid,"content":body}),
                "main",
            )
            .await
            .0;
        assert!(status.is_success());
        assert_eq!(frame(&mut main, "delivered").await["request_id"], rid);
        let queued = frame(&mut main, "user_message_queued").await;
        assert!(
            queued["content"]
                .as_str()
                .is_some_and(|content| content == body)
        );
        assert_eq!(
            frame(&mut main, "user_message_committed").await["request_id"],
            rid
        );
        assert_eq!(frame(&mut main, "done").await["request_id"], rid);
    }
    let status = gateway
        .post(
            "send",
            json!({"session_id":"other-text","request_id":"ordinary","content":"independent"}),
            "other",
        )
        .await
        .0;
    assert!(status.is_success());
    assert_eq!(
        frame(&mut other, "delivered").await["session_id"],
        "other-text"
    );
    assert_eq!(
        frame(&mut other, "user_message_queued").await["content"],
        "independent"
    );
    frame(&mut other, "user_message_committed").await;
    frame(&mut other, "done").await;
    drop(main);
    drop(other);
    gateway.end().await;
    owner.shutdown().await.unwrap();
}

#[tokio::test]
async fn wake_done_receipt_survives_cancellation_after_input_preparation() {
    let f = Fixture::new();
    let sessions = f.sessions();
    let sid = "wake-preparing";
    f.create(&sessions, sid).await;
    *f.store.faults.slow_append.lock().unwrap() = Some("user".into());
    let mut watch = f.sub(&sessions, sid, false).await;
    let cancel = f.cancel.child_token();
    let mut envelope = input(sid, "wake-receipt", "wake envelope");
    envelope.sender = Some(MessageSender::Wake);
    let mut committed = sessions
        .post_message(envelope, &cancel, true)
        .await
        .unwrap()
        .unwrap();
    bounded(f.store.faults.entered.notified()).await;
    assert!(futures_util::poll!(&mut committed).is_pending());
    cancel.cancel();
    assert!(futures_util::poll!(&mut committed).is_pending());
    f.store.faults.release.notify_one();
    bounded(committed).await.unwrap();
    assert_eq!(take(&mut watch, "done").await.request_id, "wake-receipt");
    assert_eq!(
        sessions.get(sid, &f.cancel).await.unwrap()["messages"][0]["content"],
        "wake envelope"
    );
    sessions.shutdown().await.unwrap();
}

#[tokio::test]
async fn canceled_queued_wake_reports_drop_and_keeps_peer_input() {
    let f = Fixture::new();
    let sessions = f.sessions();
    let sid = "wake-queued";
    f.create(&sessions, sid).await;
    let live = sessions.core.live(sid).unwrap();
    let writer = live.agent.lock().await;
    let mut watch = f.sub(&sessions, sid, false).await;
    let cancel = f.cancel.child_token();
    let mut envelope = input(sid, "wake-drop", "must not enter history");
    envelope.sender = Some(MessageSender::Wake);
    let mut committed = sessions
        .post_message(envelope, &cancel, true)
        .await
        .unwrap()
        .unwrap();
    assert!(futures_util::poll!(&mut committed).is_pending());
    f.send(&sessions, sid, "peer", "peer remains queued")
        .await
        .unwrap();
    cancel.cancel();
    assert_eq!(
        bounded(committed).await.unwrap_err().kind,
        ErrorKind::Cancelled
    );
    assert_eq!(
        take(&mut watch, "user_messages_dropped").await.fields["origin_request_ids"],
        json!(["wake-drop"])
    );
    drop(writer);
    assert_eq!(take(&mut watch, "done").await.request_id, "peer");
    let result = sessions.get(sid, &f.cancel).await.unwrap();
    assert_eq!(result["messages"].as_array().unwrap().len(), 2);
    assert_eq!(result["messages"][0]["content"], "peer remains queued");
    sessions.shutdown().await.unwrap();
}

#[tokio::test]
async fn initialization_and_idle_interrupts_allocate_a_request_id_per_fact() {
    let f = Fixture::new();
    let sessions = f.sessions();
    let id = "independent-request-ids";
    f.create(&sessions, id).await;
    let mut seen = std::collections::HashSet::new();
    for replay in [true, false, true] {
        let mut watch = f.sub(&sessions, id, replay).await;
        let kinds = if replay {
            &["sync_session", "session_init", "context_stats"][..]
        } else {
            &["session_init", "context_stats"][..]
        };
        for kind in kinds {
            let frame = bounded(watch.events.next()).await.unwrap().unwrap();
            assert_eq!(&frame.kind, kind);
            assert_eq!(frame.session_id.as_deref(), Some(id));
            assert!(seen.insert(frame.request_id.clone()));
        }
    }

    let mut first = f.sub(&sessions, id, false).await;
    let mut second = f.sub(&sessions, id, false).await;
    let (one, two) = tokio::join!(
        sessions.interrupt(id, &f.cancel),
        sessions.interrupt(id, &f.cancel)
    );
    one.unwrap();
    two.unwrap();
    let entry = f.store.resolve(id, &f.cancel).await.unwrap().unwrap();
    let log = f.store.open_log(&entry, &f.cancel).await.unwrap();
    let mut records = log.records(f.cancel.child_token()).await.unwrap();
    let mut persisted = std::collections::HashMap::new();
    while let Some(row) = records.next().await {
        let row = row.unwrap();
        if str_field(&row, "type") == Some("interrupted") {
            assert!(
                persisted
                    .insert(row["request_id"].as_str().unwrap().to_owned(), row)
                    .is_none()
            );
        }
    }
    assert_eq!(persisted.len(), 2);
    for _ in 0..2 {
        let notification = take(&mut first, "interrupted").await;
        let observed = take(&mut second, "interrupted").await;
        assert!(seen.insert(notification.request_id.clone()));
        assert_eq!(notification.request_id, observed.request_id);
        assert_eq!(notification.fields["dropped_request_ids"], json!([]));
        assert_eq!(observed.fields, notification.fields);
        assert!(notification.uuid.is_some());
        assert_eq!(observed.uuid, notification.uuid);
        assert_eq!(
            persisted[&notification.request_id]["uuid"],
            json!(notification.uuid)
        );
    }
    sessions.shutdown().await.unwrap();
}

#[tokio::test]
async fn shared_refresh_deduplicates_confirmed_facts_in_each_subscription() {
    let f = Fixture::new();
    let sessions = f.sessions();
    let id = "shared-refresh";
    f.create(&sessions, id).await;
    let live = sessions.core.live(id).unwrap();
    let cancel_first = f.cancel.child_token();
    let mut first = sessions
        .subscribe(
            SessionSubscription {
                session_id: id.into(),
                client_id: "first".into(),
                replay: false,
                kinds: None,
            },
            cancel_first.clone(),
        )
        .await
        .unwrap();
    let mut peer = f.sub(&sessions, id, false).await;
    for subscription in [&mut first, &mut peer] {
        take(subscription, "context_stats").await;
    }
    let fact = |text| {
        event(
            id,
            "stream",
            "diff_content",
            object(json!({"content":text})),
            true,
        )
    };
    let old = fact("already in cut");
    live.persist_event(&old).await.unwrap();
    let cause = |request| {
        event(
            id,
            request,
            "session_history_refreshed",
            Document::new(),
            false,
        )
    };
    live.bus
        .publish(Audience::Session, cause("batch-1"))
        .unwrap();
    live.bus.publish(Audience::Session, old.clone()).unwrap();
    let new = fact("after cut");
    live.persist_event(&new).await.unwrap();
    live.bus.publish(Audience::Session, new.clone()).unwrap();
    for subscription in [&mut first, &mut peer] {
        let refresh = bounded(subscription.events.next()).await.unwrap().unwrap();
        assert_eq!(refresh.kind, "session_history_refreshed");
        assert_eq!(refresh.fields["events"].as_array().unwrap().len(), 1);
        assert_eq!(refresh.fields["events"][0]["uuid"], json!(old.uuid));
        let next = bounded(subscription.events.next()).await.unwrap().unwrap();
        assert_eq!(next.uuid, new.uuid);
    }
    let (gate, entered, release) = BlockingGate::new();
    *live.bus.refresh_gate.lock().unwrap() = Some(gate);
    live.bus
        .publish(Audience::Session, cause("batch-2"))
        .unwrap();
    let first_refresh = first.events.next();
    tokio::pin!(first_refresh);
    tokio::select! {
        _ = &mut first_refresh => panic!("refresh returned before its gate"),
        ready = bounded(entered) => ready.unwrap(),
    }
    cancel_first.cancel();
    let failure = bounded(&mut first_refresh).await.unwrap().unwrap_err();
    assert_eq!(failure.kind, ErrorKind::Cancelled);
    live.bus.publish(Audience::Session, new.clone()).unwrap();
    let delta = event(
        id,
        "stream",
        "text",
        object(json!({"content":"live tail"})),
        false,
    );
    live.bus.publish(Audience::Session, delta).unwrap();
    let refresh = bounded(peer.events.next()).await.unwrap().unwrap();
    assert_eq!(refresh.request_id, "batch-2");
    assert_eq!(refresh.fields["events"][1]["uuid"], json!(new.uuid));
    let next = bounded(peer.events.next()).await.unwrap().unwrap();
    assert_eq!(next.kind, "text");
    assert_eq!(next.fields["content"], "live tail");
    release.send(()).unwrap();
    sessions.shutdown().await.unwrap();
}

#[tokio::test]
async fn admitted_jobs_pass_old_request_and_control_counts_and_shutdown_drains_them() {
    let f = Fixture::new();
    let sessions = f.sessions();
    f.create(&sessions, "peer").await;
    let (entered, mut admissions) = tokio::sync::mpsc::unbounded_channel();
    let release = CancellationToken::new();
    let mut jobs = tokio::task::JoinSet::new();
    for index in 0..321 {
        let owner = sessions.clone();
        let cancel = f.cancel.clone();
        let release = release.clone();
        let entered = entered.clone();
        jobs.spawn(async move {
            owner
                .job(&cancel, move |_, _| async move {
                    entered.send(index).unwrap();
                    release.cancelled().await;
                    Ok(index)
                })
                .await
        });
    }
    let mut started = Vec::new();
    bounded(async {
        for _ in 0..321 {
            tokio::select! {
                entry = admissions.recv() => started.push(entry.unwrap()),
                early = jobs.join_next() => panic!("job completed before release: {early:?}"),
            }
        }
    })
    .await;
    started.sort_unstable();
    assert_eq!(started, (0..321).collect::<Vec<_>>());
    let mut peer = f.sub(&sessions, "peer", false).await;
    f.send(&sessions, "peer", "new-input", "still admitted")
        .await
        .unwrap();
    assert_eq!(take(&mut peer, "done").await.request_id, "new-input");
    sessions.interrupt("peer", &f.cancel).await.unwrap();
    assert_eq!(
        take(&mut peer, "interrupted").await.fields["dropped_request_ids"],
        json!([])
    );
    let shutdown = sessions.shutdown();
    tokio::pin!(shutdown);
    assert!(futures_util::poll!(&mut shutdown).is_pending());
    assert_eq!(
        f.send(&sessions, "peer", "too-late", "closed")
            .await
            .unwrap_err()
            .kind,
        ErrorKind::Unavailable
    );
    release.cancel();
    let mut completed = Vec::new();
    while let Some(result) = jobs.join_next().await {
        completed.push(result.unwrap().unwrap());
    }
    completed.sort_unstable();
    assert_eq!(completed, started);
    bounded(shutdown).await.unwrap();
}

#[tokio::test]
async fn gate_serializes_past_old_waiter_count_and_unlinks_cancelled_requests() {
    let f = Fixture::new();
    let owner = f.sessions();
    let gate = owner.core.gate("same-id");
    let held = gate.lock(&f.cancel).await.unwrap();
    let cancelled = f.cancel.child_token();
    let removed = gate.lock(&cancelled);
    tokio::pin!(removed);
    assert!(futures_util::poll!(&mut removed).is_pending());
    let mut waiters = Vec::new();
    for _ in 0..20 {
        let mut waiter = Box::pin(gate.lock(&f.cancel));
        assert!(futures_util::poll!(&mut waiter).is_pending());
        waiters.push(waiter);
    }
    cancelled.cancel();
    assert_eq!(removed.await.unwrap_err().kind, ErrorKind::Cancelled);
    drop(held);
    for mut waiter in waiters {
        let guard = futures_util::poll!(&mut waiter);
        assert!(matches!(guard, std::task::Poll::Ready(Ok(_))));
        drop(guard);
    }
    owner.shutdown().await.unwrap();
}
