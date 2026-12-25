use super::*;
use crate::boundary::{Shutdown, config::Paths, storage::HistoryLog};
use crate::session::api::SessionHttp;
use crate::session::owner::tests::{BlockingGate, Config, Fixture, bounded, context, take};

#[tokio::test]
async fn history_owner_confirms_long_terminal_tail_and_checks_retry_cut() {
    let fixture = Fixture::new();
    let temp = tempfile::tempdir().unwrap();
    let token = CancellationToken::new();
    let storage = crate::storage::open(
        Paths {
            core: temp.path().join("core"),
            sessions: temp.path().join("sessions"),
        },
        token.clone(),
    )
    .await
    .unwrap();
    let ops = Ops::new(
        Arc::new(Config(Document::new())),
        storage.db.clone(),
        storage.usage_reads.clone(),
        storage.audit_writer.clone(),
        storage.audit_witness.clone(),
    )
    .unwrap();
    let sessions = fixture.sessions();
    let owner = Owner {
        core: OnceLock::from(Arc::downgrade(&sessions.core)),
        ops,
    };
    let id = "confirmed-tail";
    fixture.create(&sessions, id).await;
    let live = sessions.core.live(id).unwrap();
    let seed = object(serde_json::json!({"role":"user","uuid":"seed","content":"root"}));
    live.log.append(vec![seed], &token).await.unwrap();
    let mut parent = "seed".to_owned();
    let mut terminal = Vec::new();
    for i in 0..18 {
        let uuid = format!("terminal-{i}");
        terminal.push(object(serde_json::json!({
            "role":"event", "type":"interrupted", "request_id":format!("turn-{i}"),
            "dropped_request_ids":[],
            "session_id":id, "uuid":uuid, "parent_uuid":parent,
        })));
        parent = uuid;
    }
    with_owner(&live, async {
        assert!(matches!(
            owner.confirmed_tail(id, 1, Some("seed"), &token).await.unwrap(),
            TailUpdate::Events(rows) if rows.is_empty()
        ));
        live.log.append(terminal.clone(), &token).await.unwrap();
        assert!(matches!(
            owner.confirmed_tail(id, 1, Some("seed"), &token).await.unwrap(),
            TailUpdate::Events(rows) if rows == terminal
        ));
        let cancel = token.child_token();
        let (gate, entered, release) = BlockingGate::new();
        let history = live.state.lock().unwrap().history.clone();
        *history.tail_gate.lock().unwrap() = Some(gate);
        let tail = owner.confirmed_tail(id, 1, Some("seed"), &cancel);
        tokio::pin!(tail);
        tokio::select! {
            result = &mut tail => panic!("terminal scan returned before the gate: {}", result.is_ok()),
            ready = bounded(entered) => ready.unwrap(),
        }
        let mut snapshot = bounded(fixture.sub(&sessions, id, true)).await;
        assert_eq!(take(&mut snapshot, "sync_session").await.fields["events"].as_array().unwrap().len(), 18);
        drop(snapshot);
        let peer_id = "tail-peer";
        bounded(fixture.create(&sessions, peer_id)).await;
        let mut peer = bounded(fixture.sub(&sessions, peer_id, false)).await;
        bounded(fixture.send(&sessions, peer_id, "independent", "peer input")).await.unwrap();
        assert_eq!(take(&mut peer, "done").await.request_id, "independent");
        cancel.cancel();
        assert!(matches!(bounded(&mut tail).await, Err(err) if err.kind == ErrorKind::Cancelled));
        let next_tail = owner.confirmed_tail(id, 1, Some("seed"), &token);
        assert!(matches!(bounded(next_tail).await.unwrap(), TailUpdate::Events(rows) if rows == terminal));
        release.send(()).unwrap();
        let next = object(serde_json::json!({"role":"user","uuid":"next","content":"new tip","parent_uuid":parent}));
        live.log.append(vec![next], &token).await.unwrap();
        assert!(matches!(
            owner.confirmed_tail(id, 1, Some("seed"), &token).await.unwrap(),
            TailUpdate::Reopen
        ));
    }).await;
    assert!(sessions.release(id, &token).await.unwrap().0);
    sessions.resume(id, None, &token).await.unwrap();
    let mut cold = fixture.sub(&sessions, id, true).await;
    let replay = take(&mut cold, "sync_session").await;
    assert_eq!(
        replay.fields["events"].as_array().unwrap().len(),
        terminal.len()
    );
    for (event, persisted) in replay.fields["events"]
        .as_array()
        .unwrap()
        .iter()
        .zip(&terminal)
    {
        assert_eq!(event["uuid"], persisted["uuid"]);
        assert_eq!(event["request_id"], persisted["request_id"]);
    }
    assert_eq!(replay.fields["messages"][1]["content"], "new tip");
    drop(cold);

    let id = "retry-cut";
    fixture.create(&sessions, id).await;
    let mut watch = fixture.sub(&sessions, id, false).await;
    fixture.send(&sessions, id, "turn", "ask").await.unwrap();
    take(&mut watch, "ask").await;
    fixture
        .send(&sessions, id, "pending", "keep")
        .await
        .unwrap();
    let live = sessions.core.live(id).unwrap();
    let capture = || ContextStats {
        message_count: 1,
        total_tokens: 19,
        context_window_tokens: 1000,
    };
    let tip = live.state.lock().unwrap().tip.clone();
    let retry = |request: &str, reset, tip| RefreshCut {
        context: context(id, request),
        cause: RefreshCause::ProviderRetry {
            reset,
            attempt: Some(2),
        },
        confirmed_tip: tip,
        committed_input_ids: Vec::new(),
        stats: capture(),
    };
    let disconnected = owner
        .refresh(retry("turn", 1, tip.clone()))
        .await
        .unwrap_err();
    assert_eq!(disconnected.kind, ErrorKind::HistoryChanged);
    with_owner(&live, async {
        assert!(matches!(
            owner
                .confirmed_tail(id, usize::MAX, tip.as_deref(), &token)
                .await
                .unwrap(),
            TailUpdate::Reopen
        ));
        owner.context_opened(id, &capture());
        owner.compaction_observed(id, "manual", CompactionSignal::Started);
        owner.compaction_observed(
            id,
            "manual",
            CompactionSignal::Generation {
                outcome: "success",
                elapsed: std::time::Duration::from_millis(1),
                usage: None,
            },
        );
        owner.compaction_observed(id, "manual", CompactionSignal::Output("plain"));
        owner.compaction_observed(id, "manual", CompactionSignal::Finished("success"));
        owner.compaction_observed(
            id,
            "auto",
            CompactionSignal::Applied {
                model: "fixture",
                original_tokens: None,
                compressed_tokens: None,
            },
        );
        owner
            .recovered_compaction(id, tip.as_deref(), &[])
            .await
            .unwrap();
        owner.refresh(retry("turn", 1, tip.clone())).await.unwrap();
        owner.refresh(retry("turn", 1, tip.clone())).await.unwrap();
        let refresh = take(&mut watch, "session_history_refreshed").await;
        assert_eq!(
            refresh.fields["pending_user_messages"][0]["origin_request_id"],
            "pending"
        );
        assert_eq!(
            owner
                .refresh(retry("stale-turn", 2, tip.clone()))
                .await
                .unwrap_err()
                .kind,
            ErrorKind::HistoryChanged
        );
        assert_eq!(
            owner
                .refresh(retry("turn", 2, Some("uncommitted-cut".into())))
                .await
                .unwrap_err()
                .kind,
            ErrorKind::HistoryChanged
        );
    })
    .await;
    let failure = futures_util::StreamExt::next(&mut watch.events)
        .await
        .unwrap()
        .unwrap_err();
    assert_eq!(failure.kind, ErrorKind::HistoryChanged);
    assert_eq!(
        failure.detail,
        "session refresh does not match the active turn"
    );
    assert!(
        futures_util::StreamExt::next(&mut watch.events)
            .await
            .is_none()
    );
    sessions.shutdown().await.unwrap();
    storage.shutdown.shutdown().await.unwrap();
}
