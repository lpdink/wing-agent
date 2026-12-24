use std::time::Duration;

use crate::boundary::config::ModelBinding;

use super::*;

async fn state(contents: Vec<String>) -> State {
    let mut parent = None;
    let records = contents
        .into_iter()
        .enumerate()
        .map(|(index, content)| {
            let id = format!("message-{index}");
            let row =
                object(json!({"uuid":id,"parent_uuid":parent,"role":"user","content":content}));
            parent = Some(id);
            Ok(row)
        })
        .collect::<Vec<_>>();
    let (history, tip) = History::load(Box::pin(futures_util::stream::iter(records)))
        .await
        .unwrap();
    State::new(
        object(json!({"template_name":"removed-template"})),
        AgentSettings {
            model: ModelBinding {
                model_id: Some("real-model".into()),
                model_name: "real-model".into(),
                provider_name: "provider".into(),
                display_name: None,
                vision: false,
                context_window_tokens: 128_000,
                keep_recent_tokens: 16_000,
            },
            workspace: None,
            system_prompt: "Actual template".into(),
            append_system_prompt: None,
            tool_refs: Vec::new(),
            skill_patterns: Vec::new(),
            rule_patterns: Vec::new(),
            max_turns: None,
            yolo: false,
            thinking: None,
            reasoning_effort: None,
        },
        history,
        tip,
    )
}

#[tokio::test]
async fn session_projection_charges_materialized_refresh_until_drop() {
    let mut state = state(vec!["ordinary text\\\"\n\0雪".repeat(128)]).await;
    state.pending.insert(
        "pending".into(),
        (Arc::new(object(json!({"content":"unsent"}))), 6),
    );
    let mut read = Snapshot::capture_read(&state);
    assert!(read.pending.is_empty());
    read.template_name = Some("default".into());
    let agent = AgentView::default();
    let cancel = CancellationToken::new();
    let replay = Snapshot::capture_replay(&state, &cancel).unwrap();
    let result = read.checked_get("sid", &agent, &cancel).unwrap();
    assert_eq!(result["template_name"], "default");
    assert_eq!(state.meta["template_name"], "removed-template");
    let initial = replay
        .checked_initial("sid", &agent, true, &cancel)
        .unwrap();
    assert_eq!(
        initial[0].fields["pending_user_messages"][0]["content"],
        "unsent"
    );
    assert_eq!(initial[0].fields["messages"], result["messages"]);
    let cause = event(
        "sid",
        "refresh-request",
        "session_history_refreshed",
        Document::new(),
        false,
    );
    let limits = ProjectionLimits {
        retained: Arc::new(Semaphore::new(MAX_RESIDENT_EVENT_BYTES)),
        ..ProjectionLimits::default()
    };
    let frame = replay
        .materialize_refresh(&cause, &agent, &limits, &cancel)
        .unwrap();
    assert_eq!(frame.event.request_id, "refresh-request");
    assert_eq!(frame.event.kind, "session_history_refreshed");
    assert_eq!(frame.event.fields, initial[0].fields);
    let used = MAX_RESIDENT_EVENT_BYTES - limits.retained.available_permits();
    assert!(
        used > frame.event.fields["messages"][0]["content"]
            .as_str()
            .unwrap()
            .len()
    );
    assert!(used < MAX_SNAPSHOT_BYTES);
    let result = replay.materialize_refresh(&cause, &agent, &limits, &cancel);
    assert_eq!(result.err().unwrap().kind, ErrorKind::Overloaded);
    drop(frame);
    assert_eq!(
        limits.retained.available_permits(),
        MAX_RESIDENT_EVENT_BYTES
    );
    cancel.cancel();
    assert_eq!(
        replay
            .materialize_refresh(&cause, &agent, &limits, &cancel)
            .err()
            .unwrap()
            .kind,
        ErrorKind::Cancelled
    );
}

#[tokio::test]
async fn session_projection_counts_escaped_output_separately_from_source() {
    let mut state = state(vec!["\0".repeat(1024 * 1024); 3]).await;
    let read = Snapshot::capture_read(&state);
    let view = AgentView::default();
    let cancel = CancellationToken::new();
    let get = read.checked_get("session", &view, &cancel).unwrap();
    let initial = read
        .checked_initial("session", &view, true, &cancel)
        .unwrap();
    assert_eq!(get["messages"], initial[0].fields["messages"]);
    assert!(
        JsonBudget::new(MAX_SNAPSHOT_BYTES)
            .charge_event(&initial[0])
            .is_err()
    );
    assert!(
        read.checked_chain(&cancel, &mut JsonBudget::new(2 * 1024 * 1024))
            .is_err()
    );
    let limits = ProjectionLimits::default();
    let cause = event(
        "session",
        "refresh",
        "session_history_refreshed",
        Document::new(),
        false,
    );
    let refresh = read
        .materialize_refresh(&cause, &view, &limits, &cancel)
        .unwrap();
    assert_eq!(refresh.event.fields, initial[0].fields);
    drop(refresh);
    assert_eq!(
        limits.retained.available_permits(),
        2 * MAX_RESIDENT_EVENT_BYTES
    );
    state.pending.insert(
        "no-room".into(),
        (Arc::new(Document::new()), MAX_SNAPSHOT_BYTES),
    );
    state.text.append_event(
        &Arc::new(event(
            "sid",
            "request",
            "text",
            object(json!({"content":"x"})),
            false,
        )),
        "content",
    );
    assert_eq!(
        Snapshot::capture_replay(&state, &cancel)
            .err()
            .unwrap()
            .kind,
        ErrorKind::Overloaded
    );
    let limited = read
        .checked_initial("session", &view, false, &cancel)
        .unwrap();
    assert_eq!(
        limited
            .iter()
            .map(|event| event.kind.as_str())
            .collect::<Vec<_>>(),
        ["session_init", "context_stats"]
    );
}

#[tokio::test]
async fn session_projection_excludes_completed_tool_timings_from_replay() {
    let mut state = state(vec![]).await;
    state.timings = object(json!({
        "active": {"running": true, "timeout_secs": 120, "elapsed_ms": 75},
        "completed": {"running": false, "timeout_secs": 120, "elapsed_ms": 25},
    }));
    let replay = Snapshot::capture(&state);
    let initial = replay
        .checked_initial(
            "session",
            &AgentView::default(),
            true,
            &CancellationToken::new(),
        )
        .unwrap();
    assert_eq!(
        initial[0].fields["tool_execution_timings"],
        json!({"active": state.timings["active"]})
    );
}

#[tokio::test]
async fn session_projection_cancellation_does_not_release_running_worker_early() {
    let limits = ProjectionLimits::default();
    let token = CancellationToken::new();
    let held = limits.reserve(&token).unwrap();
    let running = limits.reserve(&token).unwrap();
    let (entered, start) = tokio::sync::oneshot::channel();
    let (release, wait) = std::sync::mpsc::channel();
    let job = tokio::spawn({
        let token = token.clone();
        async move {
            running
                .run(&token, move |token| {
                    entered.send(()).unwrap();
                    wait.recv_timeout(Duration::from_secs(5)).unwrap();
                    check_projection_cancel(token)
                })
                .await
        }
    });
    start.await.unwrap();
    let healthy = CancellationToken::new();
    assert_eq!(
        limits.reserve(&healthy).err().unwrap().kind,
        ErrorKind::Overloaded
    );
    token.cancel();
    assert_eq!(job.await.unwrap().unwrap_err().kind, ErrorKind::Cancelled);
    assert_eq!(
        limits.reserve(&token).err().unwrap().kind,
        ErrorKind::Cancelled
    );
    assert_eq!(
        limits.reserve(&healthy).err().unwrap().kind,
        ErrorKind::Overloaded
    );
    release.send(()).unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        while limits.workers.available_permits() == 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    drop(held);
    let result = limits
        .reserve(&healthy)
        .unwrap()
        .run(&healthy, |_| Ok("next session"))
        .await
        .unwrap();
    assert_eq!(result, "next session");
}

#[tokio::test]
async fn session_media_projection_preserves_names_and_supplies_the_public_null() {
    let mut state = state(Vec::new()).await;
    let unnamed = json!({"id":"a".repeat(64),"mime":"image/png","bytes":79,"width":2,"height":2});
    let named = json!({"id":"b".repeat(64),"mime":"image/png","bytes":81,"width":3,"height":2,"name":"diagram.png"});
    let row = object(json!({
        "uuid":"media-message", "role":"user", "content":"two pictures", "media":[unnamed, named]
    }));
    let (history, tip) = History::load(Box::pin(futures_util::stream::iter([Ok(row)])))
        .await
        .unwrap();
    state.history = history;
    state.tip = tip;
    let read = Snapshot::capture_read(&state);
    let replay = Snapshot::capture(&state);
    let view = AgentView::default();
    let cancel = CancellationToken::new();
    let get = read.checked_get("sid", &view, &cancel).unwrap();
    let initial = replay.checked_initial("sid", &view, true, &cancel).unwrap();
    let event = event(
        "sid",
        "refresh",
        "session_history_refreshed",
        Document::new(),
        false,
    );
    let refresh = replay
        .materialize_refresh(&event, &view, &ProjectionLimits::default(), &cancel)
        .unwrap();
    let stored = state.history.get("media-message").unwrap();
    let mut public_unnamed = unnamed;
    public_unnamed["name"] = Value::Null;
    assert_eq!(get["messages"][0]["media"], json!([public_unnamed, named]));
    assert_eq!(get["messages"], initial[0].fields["messages"]);
    assert_eq!(get["messages"], refresh.event.fields["messages"]);
    assert!(!stored["media"][0].as_object().unwrap().contains_key("name"));
}
