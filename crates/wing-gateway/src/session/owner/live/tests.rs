use super::*;
use crate::boundary::{config::ModelBinding, message::RequestContext};

fn input(id: impl Into<String>) -> InboundMessage {
    InboundMessage {
        context: RequestContext {
            session_id: "batch".into(),
            request_id: id.into(),
            client_id: None,
        },
        content: "body".into(),
        media: vec![],
        tool_call_id: None,
        origin_session_id: None,
        sender: None,
    }
}

fn state() -> Arc<Mutex<State>> {
    let settings = AgentSettings {
        model: ModelBinding {
            model_id: None,
            model_name: "probe".into(),
            provider_name: "probe".into(),
            display_name: None,
            vision: false,
            context_window_tokens: 4096,
            keep_recent_tokens: 1024,
        },
        workspace: None,
        system_prompt: String::new(),
        append_system_prompt: None,
        tool_refs: vec![],
        skill_patterns: vec![],
        rule_patterns: vec![],
        max_turns: None,
        yolo: false,
        thinking: None,
        reasoning_effort: None,
    };
    Arc::new(Mutex::new(State::new(
        Document::new(),
        settings,
        Arc::default(),
        None,
    )))
}

fn enqueue(state: &Mutex<State>, id: &str) {
    let mut state = state.lock().unwrap();
    let message = input(id);
    state.preflight(&message).unwrap();
    state.enqueue(message);
}

#[tokio::test]
async fn steer_retry_keeps_queue_order_and_confirmed_batch_cannot_requeue() {
    let state = state();
    let mut inbox = Inbox(state.clone());
    let cancel = CancellationToken::new();
    enqueue(&state, "first");
    let batch = inbox.try_reserve(&cancel).await.unwrap().unwrap();
    enqueue(&state, "second");
    assert!(inbox.try_reserve(&cancel).await.is_err());
    assert!(state.lock().unwrap().preflight(&input("first")).is_err());
    batch.settle(SteerDisposition::Retry).await.unwrap();
    let batch = inbox.try_reserve(&cancel).await.unwrap().unwrap();
    assert_eq!(
        batch
            .messages()
            .iter()
            .map(|message| message.context.request_id.as_str())
            .collect::<Vec<_>>(),
        ["first", "second"]
    );
    state.lock().unwrap().commit_preparing();
    assert_eq!(
        batch
            .settle(SteerDisposition::Retry)
            .await
            .unwrap_err()
            .kind,
        ErrorKind::Conflict
    );
    assert!(state.lock().unwrap().queue.is_empty());
    assert_eq!(state.lock().unwrap().pending_bytes, 0);
    for index in 0..RECENT_IDS + 1 {
        state
            .lock()
            .unwrap()
            .remember(vec![format!("recent-{index}")]);
    }
    assert!(state.lock().unwrap().check_request_id("recent-0").is_ok());
    assert!(state.lock().unwrap().check_request_id("recent-1").is_err());
    enqueue(&state, "unconfirmed");
    let batch = inbox.try_reserve(&cancel).await.unwrap().unwrap();
    drop(batch);
    assert_eq!(
        state.lock().unwrap().require_open().unwrap_err().kind,
        ErrorKind::WriteUncertain
    );
}

#[tokio::test]
async fn inbox_budget_is_shared_through_steer_retry_cancel_and_commit() {
    let first = state();
    let second = state();
    let third = state();
    let budget = Arc::new(Semaphore::new(2100));
    for owner in [&first, &second, &third] {
        owner.lock().unwrap().inbox_budget = budget.clone();
    }
    enqueue(&first, "a");
    enqueue(&second, "b");
    let overloaded = || {
        third
            .lock()
            .unwrap()
            .preflight(&input("c"))
            .unwrap_err()
            .kind
    };
    assert_eq!(overloaded(), ErrorKind::Overloaded);
    let mut inbox = Inbox(first.clone());
    let cancel = CancellationToken::new();
    let batch = inbox.try_reserve(&cancel).await.unwrap().unwrap();
    assert_eq!(overloaded(), ErrorKind::Overloaded);
    batch.settle(SteerDisposition::Retry).await.unwrap();
    assert_eq!(overloaded(), ErrorKind::Overloaded);
    assert_eq!(second.lock().unwrap().drop_queue(), ["b"]);
    let claim = {
        let mut state = third.lock().unwrap();
        state.preflight(&input("c")).unwrap();
        InputClaim::register(&third, &mut state, "c")
    };
    drop(claim);
    enqueue(&third, "c");
    let batch = inbox.try_reserve(&cancel).await.unwrap().unwrap();
    first
        .lock()
        .unwrap()
        .commit_confirmed_inputs(vec!["a".into()]);
    batch.settle(SteerDisposition::Committed).await.unwrap();
    assert_eq!(third.lock().unwrap().drop_queue(), ["c"]);
    assert_eq!(budget.available_permits(), 2100);
}

#[test]
fn bash_clock_snapshot_advances_and_removes_only_the_finishing_call() {
    let state = state();
    let mut state = state.lock().unwrap();
    let cancel = CancellationToken::new();
    state.active = Some(Active {
        tool_epoch: cancel.child_token(),
        cancel,
        finished: CancellationToken::new(),
        started: String::new(),
        request: "current".into(),
        dropped: Vec::new(),
        interrupted: false,
        interrupt_reported: false,
        steer_terminal_error: None,
        finishing: false,
    });
    let timing = |request, call, running, ms| {
        event(
            "batch",
            request,
            "tool_execution_timing",
            object(
                json!({"tool_call_id":call, "timing":{"elapsed_ms":ms,"running":running,"timeout_secs":120}}),
            ),
            false,
        )
    };
    state.observe_timing(&timing("current", "a", true, 0));
    state.observe_timing(&timing("current", "b", true, 10));
    state.timing_started.get_mut("b").unwrap().received -= Duration::from_millis(200);
    state.observe_timing(&timing("old", "b", false, 27));
    state.observe_timing(&timing("current", "a", false, 42));
    let snapshot = state.timing_snapshot();
    assert_eq!(
        snapshot.keys().map(String::as_str).collect::<Vec<_>>(),
        ["b"]
    );
    assert!(snapshot["b"]["elapsed_ms"].as_u64().unwrap() >= 210);
    state.clear_stream();
    assert!(state.timing_snapshot().is_empty());
}

#[test]
fn stream_snapshots_keep_large_chunks_and_the_original_byte_count() {
    let small = "start\"\n";
    let large = "雪\r".repeat(STREAM_CHUNK_BYTES);
    let mut draft = StreamText::default();
    draft.append(small, None, json_string_bytes(small));
    draft.append(
        &large,
        Some(Arc::from(large.as_str())),
        json_string_bytes(&large),
    );
    let snapshot = draft.clone();
    draft.append("later", None, json_string_bytes("later"));
    let prior = format!("{small}{large}");
    assert_eq!(snapshot.materialize(), prior);
    assert_eq!(
        snapshot.wire_bytes(),
        serde_json::to_vec(&prior).unwrap().len()
    );
    assert_eq!(draft.materialize(), format!("{prior}later"));
}
