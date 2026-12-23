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

#[tokio::test]
async fn steer_retry_keeps_queue_order_and_confirmed_batch_cannot_requeue() {
    let state = state();
    let mut inbox = Inbox(state.clone());
    let cancel = CancellationToken::new();
    state.lock().unwrap().enqueue(input("first"));
    let batch = inbox.try_reserve(&cancel).await.unwrap().unwrap();
    state.lock().unwrap().enqueue(input("second"));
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
    state.lock().unwrap().enqueue(input("unconfirmed"));
    let batch = inbox.try_reserve(&cancel).await.unwrap().unwrap();
    drop(batch);
    assert_eq!(
        state.lock().unwrap().require_open().unwrap_err().kind,
        ErrorKind::WriteUncertain
    );
}
