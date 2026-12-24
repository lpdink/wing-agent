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
    assert_eq!(state.lock().unwrap().pending.len(), 0);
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
async fn inbox_keeps_all_inputs_past_local_and_process_limits_through_retry_and_cancel() {
    let owners: Vec<_> = (0..10).map(|_| state()).collect();
    let large = "x".repeat(7 * 1024 * 1024);
    for (index, owner) in owners.iter().enumerate() {
        let mut message = input(format!("large-{index}"));
        message.content = large.clone();
        let mut state = owner.lock().unwrap();
        state.preflight(&message).unwrap();
        state.enqueue(message);
    }
    let first = &owners[0];
    for n in 0..65 {
        enqueue(first, &format!("input-{n}"));
    }
    let mut extra = input("extra");
    extra.content = "x".repeat(10 * 1024 * 1024);
    {
        let mut state = first.lock().unwrap();
        state.preflight(&extra).unwrap();
        state.enqueue(extra);
    }
    let cancel = CancellationToken::new();
    let mut inbox = Inbox(first.clone());
    let batch = inbox.try_reserve(&cancel).await.unwrap().unwrap();
    assert_eq!(batch.messages().len(), 67);
    assert_eq!(batch.messages()[0].content, large);
    assert_eq!(batch.messages()[66].content.len(), 10 * 1024 * 1024);
    batch.settle(SteerDisposition::Retry).await.unwrap();
    let batch = inbox.try_reserve(&cancel).await.unwrap().unwrap();
    let ids: Vec<_> = batch
        .messages()
        .iter()
        .map(|item| item.context.request_id.clone())
        .collect();
    assert_eq!(
        ids[1..66],
        (0..65).map(|n| format!("input-{n}")).collect::<Vec<_>>()
    );
    assert_eq!(ids[66], "extra");
    first.lock().unwrap().commit_confirmed_inputs(ids);
    batch.settle(SteerDisposition::Committed).await.unwrap();
    assert_eq!(first.lock().unwrap().pending.len(), 0);
    assert_eq!(
        first
            .lock()
            .unwrap()
            .preflight(&input("extra"))
            .unwrap_err()
            .kind,
        ErrorKind::InvalidInput
    );
    for (n, owner) in owners.iter().enumerate().skip(1) {
        let id = format!("large-{n}");
        assert_eq!(owner.lock().unwrap().drop_queue(), [id.as_str()]);
        let claim = {
            let mut state = owner.lock().unwrap();
            state.preflight(&input(&id)).unwrap();
            let claim = InputClaim::register(owner, &mut state, &id);
            assert_eq!(
                state.preflight(&input(&id)).unwrap_err().kind,
                ErrorKind::InvalidInput
            );
            claim
        };
        drop(claim);
        enqueue(owner, &id);
        assert_eq!(owner.lock().unwrap().drop_queue(), [id.as_str()]);
    }
}

#[tokio::test]
async fn durable_steer_drop_releases_evicted_rids_only_after_its_receipt() {
    let owner = state();
    let cancel = CancellationToken::new();
    let ids: Vec<_> = (0..=RECENT_IDS)
        .map(|index| format!("batch-{index}"))
        .collect();
    for id in &ids {
        enqueue(&owner, id);
    }
    let (reply, response) = oneshot::channel();
    let wake_cancel = cancel.child_token();
    owner.lock().unwrap().pending_inputs[&ids[0]].wake = Some(WakeInput {
        write: None,
        cancel: wake_cancel.clone(),
        reply,
    });
    let mut inbox = Inbox(owner.clone());
    let batch = inbox.try_reserve(&cancel).await.unwrap().unwrap();
    wake_cancel.cancel();
    {
        let mut state = owner.lock().unwrap();
        assert!(!state.cancel_queued_wake(&ids[0]));
        state.commit_confirmed_inputs(ids.clone());
        assert_eq!(state.recent.len(), RECENT_IDS);
        assert!(!state.recent.contains(&ids[0]));
        assert_eq!(
            state.check_request_id(&ids[0]).unwrap_err().kind,
            ErrorKind::InvalidInput
        );
        assert!(state.pending.is_empty());
    }
    assert_eq!(
        inbox.try_reserve(&cancel).await.err().unwrap().kind,
        ErrorKind::Conflict
    );
    response.await.unwrap().unwrap();
    drop(batch);
    let state = owner.lock().unwrap();
    assert!(state.require_open().is_ok());
    assert!(state.check_request_id(&ids[0]).is_ok());
    assert!(state.check_request_id(&ids[1]).is_err());
}

#[tokio::test]
async fn partial_and_unknown_steer_settlement_fence_unconfirmed_inputs_without_retry() {
    for disposition in [SteerDisposition::Retry, SteerDisposition::Uncertain] {
        let owner = state();
        let cancel = CancellationToken::new();
        enqueue(&owner, "first");
        enqueue(&owner, "second");
        let (reply, mut response) = oneshot::channel();
        owner.lock().unwrap().pending_inputs["second"].wake = Some(WakeInput {
            write: None,
            cancel: cancel.child_token(),
            reply,
        });
        let mut inbox = Inbox(owner.clone());
        let batch = inbox.try_reserve(&cancel).await.unwrap().unwrap();
        if disposition == SteerDisposition::Retry {
            owner
                .lock()
                .unwrap()
                .commit_confirmed_inputs(vec!["first".into()]);
            assert_eq!(
                batch.settle(disposition).await.unwrap_err().kind,
                ErrorKind::WriteUncertain
            );
        } else {
            batch.settle(disposition).await.unwrap();
        }
        let mut state = owner.lock().unwrap();
        assert!(state.fenced);
        assert!(state.queue.is_empty());
        assert!(!state.recent.contains("second"));
        assert_eq!(
            state.recent.contains("first"),
            disposition == SteerDisposition::Retry
        );
        assert!(state.pending.contains_key("second"));
        assert!(matches!(
            response.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        ));
        state.settle_pending(
            "second",
            Err(error(ErrorKind::WriteUncertain, "unconfirmed write")),
        );
        assert_eq!(
            response.try_recv().unwrap().unwrap_err().kind,
            ErrorKind::WriteUncertain
        );
    }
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
        published_interrupt_rid: None,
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
    let text = |value| {
        Arc::new(event(
            "sid",
            "request",
            "text",
            object(json!({"content":value})),
            false,
        ))
    };
    draft.append_event(&text(small), "content");
    draft.append_event(&text(large.as_str()), "content");
    let snapshot = draft.clone();
    draft.append_event(&text("later"), "content");
    let prior = format!("{small}{large}");
    assert_eq!(snapshot.materialize(), prior);
    assert_eq!(
        snapshot.wire_bytes(),
        serde_json::to_vec(&prior).unwrap().len()
    );
    assert_eq!(draft.materialize(), format!("{prior}later"));
}

struct NoWake;

#[async_trait]
impl WakeEvents for NoWake {
    async fn accept(
        &self,
        _: crate::boundary::services::WakeSignal,
        _: &CancellationToken,
    ) -> Result<()> {
        Ok(())
    }

    async fn cancel_for_session(&self, _: &str, _: &CancellationToken) -> Result<usize> {
        Ok(0)
    }
}

fn pressure_bus(id: &str) -> (Arc<Bus>, mpsc::UnboundedReceiver<WakeHandoff>) {
    let (wake, receiver) = mpsc::unbounded_channel();
    let state = state();
    let cancel = CancellationToken::new();
    state.lock().unwrap().active = Some(Active {
        tool_epoch: cancel.child_token(),
        cancel,
        finished: CancellationToken::new(),
        started: String::new(),
        request: "running".into(),
        dropped: Vec::new(),
        interrupted: false,
        published_interrupt_rid: None,
        steer_terminal_error: None,
        finishing: false,
    });
    (
        Arc::new(Bus {
            subscribers: Hub::default(),
            refresh_gate: Mutex::default(),
            state,
            list: Arc::default(),
            id: id.into(),
            wake,
            wake_events: Arc::new(NoWake),
            ops: None,
            database: None,
            control: OnceLock::new(),
            wake_rejection: Arc::default(),
            done_loss: None,
            ask_epoch: Mutex::default(),
        }),
        receiver,
    )
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn session_event_publication_keeps_complete_shared_snapshot_and_event_order() {
    use futures_util::StreamExt;
    let (large_tool, _) = pressure_bus("large-tool");
    let waiting = tokio::spawn(async move {
        let args = json!({"tree":vec![json!({"key":[1, 2, 3]}); 4096]});
        large_tool
            .publish(
                Audience::Session,
                event(
                    "large-tool",
                    "running",
                    "tool_call",
                    object(json!({"tool_call_id":"busy", "tool_name":"Remote", "tool_args":args})),
                    false,
                ),
            )
            .unwrap();
        let state = large_tool.state.lock().unwrap();
        assert_eq!(
            state.tools.get("busy").unwrap().arguments(),
            args.as_object()
        );
    });
    let (bus, mut wake) = pressure_bus("third");
    let cancel = CancellationToken::new();
    let mut existing = bus
        .subscribers
        .subscribe(
            Filter {
                client_id: "existing".into(),
                kinds: None,
                socket: None,
            },
            cancel.child_token(),
        )
        .unwrap();
    let (one, _) = pressure_bus("large-text");
    let producer = tokio::spawn(async move {
        let emit = |kind, data| {
            bus.publish(
                Audience::Session,
                event("third", "running", kind, object(data), false),
            )
        };
        let args = json!({"color":"blue", "count":3});
        emit(
            "assistant_turn",
            json!({"content_blocks":[{"type":"text","text":"Choose"},
            {"type":"tool_use","name":"AskUserQuestion","id":"choice","input":args}]}),
        )
        .unwrap();
        emit(
            "tool_call",
            json!({"tool_call_id":"choice","tool_name":"AskUserQuestion","tool_args":args}),
        )
        .unwrap();
        emit(
            "ask",
            json!({"tool_call_id":"choice","questions":[{"question":"Choose?"}]}),
        )
        .unwrap();
        emit(
            "context_stats",
            json!({"system_prompt_parts":["s".repeat(1024 * 1024)],"message_count":42}),
        )
        .unwrap();
        emit("tool_call", json!({"tool_call_id":"choice","tool_name":"stale duplicate","tool_args":{"color":"red"}})).unwrap();
        let reply = "abc\"雪".repeat(620_000);
        one.publish(
            Audience::Session,
            event(
                "large-text",
                "running",
                "text",
                object(json!({"content":reply})),
                false,
            ),
        )
        .unwrap();
        one.publish(
            Audience::Session,
            event(
                "large-text",
                "running",
                "text",
                object(json!({"content":"ท้าย"})),
                false,
            ),
        )
        .unwrap();
        assert_eq!(one.state.lock().unwrap().text.materialize(), reply + "ท้าย");
        let state = bus.state.lock().unwrap();
        let snapshot = Snapshot::capture_replay(&state, &CancellationToken::new()).unwrap();
        let events = snapshot
            .initial(
                "third",
                &AgentView::default(),
                true,
                &CancellationToken::new(),
            )
            .unwrap();
        assert_eq!(events[0].fields["status"], "waiting");
        assert_eq!(
            events[0].fields["uncommitted"]["tool_calls"][0]["arguments"],
            args
        );
        assert_eq!(events[0].fields["uncommitted"]["content"], "Choose");
        assert_eq!(
            events[0].fields["uncommitted"]["tool_calls"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
        assert_eq!(events[2].fields["message_count"], 42);
        assert_eq!(
            events[2].fields["system_prompt_parts"][0]
                .as_str()
                .unwrap()
                .len(),
            1024 * 1024
        );
    });
    tokio::time::timeout(Duration::from_secs(5), producer)
        .await
        .unwrap()
        .unwrap();
    waiting.await.unwrap();
    for kind in [
        "assistant_turn",
        "tool_call",
        "ask",
        "context_stats",
        "tool_call",
    ] {
        let Delivery::Event(event) = existing.next().await.unwrap().unwrap() else {
            panic!("expected live event");
        };
        assert_eq!(event.kind, kind);
    }
    assert_eq!(
        wake.try_recv().unwrap().event.fields["tool_call_id"],
        "choice"
    );
}

#[tokio::test]
async fn session_tool_snapshots_keep_all_timings_arguments_and_stream_fragments() {
    let (bus, _) = pressure_bus("busy");
    for n in 0..257 {
        bus.publish(Audience::Session, event("busy", "running", "tool_execution_timing",
            object(json!({"tool_call_id":format!("call-{n}"), "timing":{"running":true,"elapsed_ms":n}})), false)).unwrap();
    }
    let arg = "z".repeat(4 * 1024 * 1024 + 1);
    bus.publish(
        Audience::Session,
        event(
            "busy",
            "running",
            "tool_call_stream",
            object(json!({"tool_call_id":"call-256", "tool_name":"test", "args_fragment":arg})),
            false,
        ),
    )
    .unwrap();
    bus.publish(Audience::Session, event("busy", "running", "tool_call",
        object(json!({"tool_call_id":"call-256", "tool_name":"test", "tool_args":{"tail":"full"}, "args_fragment":"end"})), false)).unwrap();
    {
        let state = bus.state.lock().unwrap();
        assert_eq!(state.timing_snapshot().len(), 257);
        let draft = &state.tools["call-256"];
        assert_eq!(draft.name(), Some("test"));
        assert_eq!(draft.fragment.materialize(), arg + "end");
        assert_eq!(draft.arguments().unwrap()["tail"], "full");
        let token = CancellationToken::new();
        assert!(Snapshot::capture_replay(&state, &token).is_ok());
    }
    bus.publish(
        Audience::Session,
        event(
            "busy",
            "running",
            "tool_call_result",
            object(json!({"tool_call_id":"call-256"})),
            false,
        ),
    )
    .unwrap();
    let state = bus.state.lock().unwrap();
    assert_eq!(state.timing_snapshot().len(), 256);
    assert!(!state.timing_snapshot().contains_key("call-256"));
}
