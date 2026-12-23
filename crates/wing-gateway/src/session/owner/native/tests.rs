use super::*;
use crate::boundary::{Shutdown, config::Paths};
use crate::session::owner::tests::{Config, Fixture, context, take};

#[tokio::test]
async fn history_owner_checks_retry_cut_and_keeps_pending_on_old_subscription() {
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
    )
    .unwrap();
    let sessions = fixture.sessions();
    let owner = Owner {
        core: OnceLock::from(Arc::downgrade(&sessions.core)),
        ops,
    };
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
    sessions.shutdown().await.unwrap();
    storage.shutdown.shutdown().await.unwrap();
}
