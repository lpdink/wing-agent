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
            Ok(row.into())
        })
        .collect::<Vec<_>>();
    let (history, tip) = History::load(
        Box::pin(futures_util::stream::iter(records)),
        &CancellationToken::new(),
    )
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
async fn session_projection_keeps_three_large_refreshes_complete() {
    let body = "x".repeat(25 * 1024 * 1024);
    let mut state = state(vec![body.clone(), body.clone()]).await;
    state.pending.insert(
        "pending".into(),
        Arc::new(object(json!({"content":"unsent"}))),
    );
    let mut read = Snapshot::capture_read(&state);
    assert!(read.pending.is_empty());
    read.template_name = Some("default".into());
    let agent = AgentView::default();
    let cancel = CancellationToken::new();
    let replay = Snapshot::capture_replay(&state, &cancel).unwrap();
    let result = read.get("sid", &agent, &cancel).unwrap();
    assert_eq!(result["template_name"], "default");
    assert_eq!(state.meta["template_name"], "removed-template");
    let initial = replay.initial("sid", &agent, true, &cancel).unwrap();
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
    let frames = (0..3)
        .map(|_| replay.materialize_refresh(&cause, &agent, &cancel).unwrap())
        .collect::<Vec<_>>();
    for frame in frames {
        assert_eq!(frame.request_id, "refresh-request");
        assert_eq!(frame.kind, "session_history_refreshed");
        assert_eq!(frame.fields, initial[0].fields);
        let messages = frame.fields["messages"].as_array().unwrap();
        assert_eq!(messages.len(), 2);
        for message in messages {
            assert_eq!(message["content"].as_str(), Some(body.as_str()));
        }
    }
    cancel.cancel();
    assert_eq!(
        replay
            .materialize_refresh(&cause, &agent, &cancel)
            .unwrap_err()
            .kind,
        ErrorKind::Cancelled
    );
}

#[tokio::test]
async fn session_projection_preserves_escaped_history_larger_than_sixty_four_mebibytes() {
    let chunks = vec!["\0".repeat(1024 * 1024); 14];
    let state = state(chunks.clone()).await;
    let read = Snapshot::capture_read(&state);
    let view = AgentView::default();
    let cancel = CancellationToken::new();
    let get = read.get("session", &view, &cancel).unwrap();
    let initial = read.initial("session", &view, true, &cancel).unwrap();
    assert_eq!(get["messages"], initial[0].fields["messages"]);
    assert!(serde_json::to_vec(&get).unwrap().len() > 64 * 1024 * 1024);
    let messages = get["messages"].as_array().unwrap();
    assert_eq!(messages.len(), chunks.len());
    for (message, content) in messages.iter().zip(chunks) {
        assert_eq!(message["content"].as_str(), Some(content.as_str()));
    }
    let initial = read.initial("session", &view, false, &cancel).unwrap();
    assert_eq!(
        initial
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
        .initial(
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
async fn projection_runs_a_third_job_before_two_held_workers_complete() {
    let first = CancellationToken::new();
    let second = CancellationToken::new();
    let mut jobs = Vec::new();
    for token in [&first, &second] {
        let (entered, start) = tokio::sync::oneshot::channel();
        let (release, wait) = std::sync::mpsc::channel();
        let (finished, settled) = tokio::sync::oneshot::channel();
        let token = token.clone();
        let job = tokio::spawn(async move {
            run(&token, move |token| {
                entered.send(()).unwrap();
                wait.recv_timeout(Duration::from_secs(5)).unwrap();
                let outcome = check_projection_cancel(token);
                finished
                    .send(outcome.as_ref().err().map(|err| err.kind))
                    .unwrap();
                outcome
            })
            .await
        });
        tokio::time::timeout(Duration::from_secs(5), start)
            .await
            .unwrap()
            .unwrap();
        jobs.push((job, release, settled));
    }
    let healthy = CancellationToken::new();
    let result = tokio::time::timeout(
        Duration::from_secs(5),
        run(&healthy, |_| Ok("next session")),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(result, "next session");
    assert!(jobs.iter().all(|(job, _, _)| !job.is_finished()));
    first.cancel();
    let (job, release, settled) = jobs.remove(0);
    assert_eq!(job.await.unwrap().unwrap_err().kind, ErrorKind::Cancelled);
    release.send(()).unwrap();
    assert_eq!(settled.await.unwrap(), Some(ErrorKind::Cancelled));
    let (job, release, settled) = jobs.remove(0);
    release.send(()).unwrap();
    assert_eq!(settled.await.unwrap(), None);
    job.await.unwrap().unwrap();
    let failed = run::<()>(&healthy, |_| panic!("injected projection failure"))
        .await
        .unwrap_err();
    assert_eq!(failed.kind, ErrorKind::Internal);
    assert!(failed.detail.contains("injected projection failure"));
}

#[tokio::test]
async fn session_media_projection_preserves_names_and_supplies_the_public_null() {
    let mut state = state(Vec::new()).await;
    let unnamed = json!({"id":"a".repeat(64),"mime":"image/png","bytes":79,"width":2,"height":2});
    let named = json!({"id":"b".repeat(64),"mime":"image/png","bytes":81,"width":3,"height":2,"name":"diagram.png"});
    let row = object(json!({
        "uuid":"media-message", "role":"user", "content":"two pictures", "media":[unnamed, named]
    }));
    let (history, tip) = History::load(
        Box::pin(futures_util::stream::iter([Ok(row.into())])),
        &CancellationToken::new(),
    )
    .await
    .unwrap();
    state.history = history;
    state.tip = tip;
    let read = Snapshot::capture_read(&state);
    let replay = Snapshot::capture(&state);
    let view = AgentView::default();
    let cancel = CancellationToken::new();
    let get = read.get("sid", &view, &cancel).unwrap();
    let initial = replay.initial("sid", &view, true, &cancel).unwrap();
    let event = event(
        "sid",
        "refresh",
        "session_history_refreshed",
        Document::new(),
        false,
    );
    let refresh = replay.materialize_refresh(&event, &view, &cancel).unwrap();
    let stored = state.history.get("media-message").unwrap();
    let mut public_unnamed = unnamed;
    public_unnamed["name"] = Value::Null;
    assert_eq!(get["messages"][0]["media"], json!([public_unnamed, named]));
    assert_eq!(get["messages"], initial[0].fields["messages"]);
    assert_eq!(get["messages"], refresh.fields["messages"]);
    assert!(!stored["media"][0].as_object().unwrap().contains_key("name"));
}

#[tokio::test]
async fn branch_projection_keeps_all_targets_above_the_previous_byte_limit() {
    let content = "🚀".repeat(100);
    let state = state(vec![content.clone(); 50_000]).await;
    let snapshot = Snapshot::capture_read(&state);
    let branches = snapshot.branches(&CancellationToken::new()).unwrap();
    assert!(serde_json::to_vec(&branches).unwrap().len() > 16 * 1024 * 1024);
    let targets = branches["targets"].as_array().unwrap();
    assert_eq!(targets.len(), 50_001);
    for (index, target) in targets[..50_000].iter().enumerate() {
        assert_eq!(target["uuid"], format!("message-{index}"));
        assert_eq!(target["content"], content);
    }
    assert_eq!(targets[50_000]["uuid"], "current");
}
