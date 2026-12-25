use std::collections::HashMap;

use axum::{
    Router,
    body::{Body, to_bytes},
    http::{Method, Request, StatusCode},
};
use tower::ServiceExt;

use crate::boundary::event::{Connection, ConnectionKey, ConnectionRegistry, Event};
use crate::session::routes;

use super::*;

type ListBinding = Option<(u64, ResultStream<Document>)>;

struct Registry {
    key: ConnectionKey,
    closed: CancellationToken,
    sessions: Mutex<HashMap<String, EventSubscription>>,
    list: Mutex<ListBinding>,
}

impl Registry {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            key: ConnectionKey {
                client_id: "composed".into(),
                instance: uuid::Uuid::new_v4(),
            },
            closed: CancellationToken::new(),
            sessions: Mutex::default(),
            list: Mutex::default(),
        })
    }

    fn current(&self, key: &ConnectionKey) -> Result<()> {
        if key == &self.key && !self.closed.is_cancelled() {
            return Ok(());
        }
        Err(error(ErrorKind::NotFound, "client not connected"))
    }

    fn take(&self, sid: &str) -> EventSubscription {
        self.sessions
            .lock()
            .unwrap()
            .remove(sid)
            .expect("subscription bound through HTTP")
    }
}

impl EventSink for Registry {
    fn publish(&self, _: Audience, _: Event) -> Result<()> {
        unreachable!("the router uses the subscription registry")
    }
}

impl ConnectionRegistry for Registry {
    fn lookup(&self, client: &str) -> Result<Connection> {
        if client != self.key.client_id {
            return Err(error(ErrorKind::NotFound, "client not connected"));
        }
        self.current(&self.key)?;
        Ok(Connection {
            key: self.key.clone(),
            closed: self.closed.clone(),
        })
    }
    fn authorize_list(&self, client: &str, token: &str) -> Result<Connection> {
        if token != "01234567890123456789012345678901" {
            return Err(error(ErrorKind::Forbidden, "invalid session list token"));
        }
        self.lookup(client)
    }
    fn bind_session(&self, key: &ConnectionKey, subscription: EventSubscription) -> Result<()> {
        self.current(key)?;
        self.sessions
            .lock()
            .unwrap()
            .insert(subscription.session_id.clone(), subscription);
        Ok(())
    }
    fn bind_session_with_initial(
        &self,
        key: &ConnectionKey,
        mut subscription: EventSubscription,
        initial: Vec<Event>,
    ) -> Result<()> {
        use futures_util::StreamExt;
        subscription.events = Box::pin(
            futures_util::stream::iter(initial.into_iter().map(Ok)).chain(subscription.events),
        );
        self.bind_session(key, subscription)
    }
    fn unbind_session(&self, key: &ConnectionKey, sid: &str) {
        if key == &self.key {
            self.sessions.lock().unwrap().remove(sid);
        }
    }
    fn bind_list(
        &self,
        key: &ConnectionKey,
        generation: u64,
        stream: ResultStream<Document>,
    ) -> Result<()> {
        self.current(key)?;
        let mut list = self.list.lock().unwrap();
        assert!(
            list.as_ref()
                .is_none_or(|(previous, _)| *previous < generation)
        );
        *list = Some((generation, stream));
        Ok(())
    }
    fn unbind_list_through(&self, key: &ConnectionKey, generation: u64) -> Result<()> {
        self.current(key)?;
        self.list
            .lock()
            .unwrap()
            .take_if(|(active, _)| *active <= generation);
        Ok(())
    }
    fn unbind_list(&self, key: &ConnectionKey, generation: u64) {
        if key == &self.key {
            self.list.lock().unwrap().take_if(|(g, _)| *g == generation);
        }
    }
}

fn request(method: Method, route: &str, body: Value) -> Request<Body> {
    Request::builder()
        .method(method)
        .uri(format!("/api/session/{route}"))
        .header("content-type", "application/json")
        .header("x-client-id", "composed")
        .body(Body::from(body.to_string()))
        .unwrap()
}

async fn json_request(app: &Router, req: Request<Body>) -> (StatusCode, Value) {
    let response = tokio::time::timeout(Duration::from_secs(10), app.clone().oneshot(req))
        .await
        .expect("HTTP response deadline")
        .unwrap();
    let code = response.status();
    let bytes = to_bytes(response.into_body(), 2 * 1024 * 1024)
        .await
        .unwrap();
    (
        code,
        serde_json::from_slice(&bytes).unwrap_or_else(|_| {
            panic!(
                "expected JSON, got {code} {}",
                String::from_utf8_lossy(&bytes)
            )
        }),
    )
}

async fn post(app: &Router, route: &str, body: Value) -> (StatusCode, Value) {
    json_request(app, request(Method::POST, route, body)).await
}

async fn get(app: &Router, route: &str) -> (StatusCode, Value) {
    json_request(app, request(Method::GET, route, Value::Null)).await
}

async fn next(sub: &mut EventSubscription) -> Result<Event> {
    tokio::time::timeout(Duration::from_secs(5), sub.events.next())
        .await
        .unwrap()
        .expect("stream ended")
}

#[tokio::test]
async fn composed_create_send_replay_and_cold_resume() {
    let fixture = Fixture::new();
    let owner = fixture.sessions();
    let registry = Registry::new();
    let app = routes(owner.clone(), registry.clone());
    let sid = "http-chain";
    let (code, identity) = post(&app, "create", json!({"session_id":sid,"title":"Composed"})).await;
    assert_eq!(code, StatusCode::OK);
    assert_eq!(identity["session_id"], sid);
    assert_eq!(identity["title"], "Composed");
    assert!(
        fixture
            .root
            .path()
            .join(sid)
            .join("metadata.json")
            .is_file()
    );
    let (code, _) = post(&app, "subscribe", json!({"session_id":sid,"replay":true})).await;
    assert_eq!(code, StatusCode::OK);
    let mut sub = registry.take(sid);
    let initial = next(&mut sub).await.unwrap();
    assert_eq!(initial.kind, "sync_session");
    assert_eq!(initial.fields["messages"], json!([]));
    for kind in ["session_init", "context_stats"] {
        assert_eq!(next(&mut sub).await.unwrap().kind, kind);
    }
    let (code, ack) = post(
        &app,
        "send",
        json!({"session_id":sid,"request_id":"request-one","content":"before restart"}),
    )
    .await;
    assert_eq!(code, StatusCode::OK);
    assert_eq!(ack, json!({"ok":true,"request_id":"request-one"}));
    let mut result_id = None;
    for kind in [
        "delivered",
        "user_message_queued",
        "user_message_committed",
        "user_message_accepted",
        "turn_started",
        "text",
        "turn_result",
        "done",
    ] {
        let event = next(&mut sub).await.unwrap();
        assert_eq!(event.kind, kind);
        assert_eq!(event.request_id, "request-one");
        assert_eq!(event.session_id.as_deref(), Some(sid));
        if event.kind == "turn_result" {
            result_id = event.uuid.clone();
        }
    }
    let response = get(&app, "branches?session_id=http-chain").await.1;
    assert_eq!(response["targets"][0]["role"], "user");
    assert_eq!(
        response["targets"][1],
        json!({"uuid":"current","content":"(current)","role":"user"})
    );
    let report = get(&app, "cache?session_id=http-chain").await.1;
    assert_eq!(
        report["summary"],
        json!({"calls":0,"prompt_tokens":0,"cached_tokens":0,"expected_tokens":0,"theory_rate":null,"actual_rate":null,"provider_debt_rate":null})
    );
    let history = tokio::fs::read_to_string(fixture.root.path().join(sid).join("history.jsonl"))
        .await
        .unwrap();
    let records: Vec<Value> = history
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let result = &records[records.len() - 2];
    assert_eq!(result["type"], "turn_result");
    assert_eq!(result["uuid"], result_id.unwrap());
    assert!(result.get("result").is_none());
    assert_eq!(records.last().unwrap()["type"], "done");
    let snapshot = get(&app, "get?session_id=http-chain").await.1;
    let status = get(&app, "status?session_id=http-chain").await.1;
    owner.shutdown().await.unwrap();

    let cold = fixture.sessions();
    let new_registry = Registry::new();
    let restarted = routes(cold.clone(), new_registry.clone());
    assert_eq!(
        get(&restarted, "status?session_id=http-chain").await.0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        post(&restarted, "resume", json!({"session_id":sid}))
            .await
            .0,
        StatusCode::OK
    );
    assert_eq!(
        get(&restarted, "status?session_id=http-chain").await.1,
        status
    );
    assert_eq!(
        post(
            &restarted,
            "subscribe",
            json!({"session_id":sid,"kinds":["turn_result","done"]})
        )
        .await
        .0,
        StatusCode::OK
    );
    let mut replay = new_registry.take(sid);
    let sync = next(&mut replay).await.unwrap();
    assert_eq!(sync.kind, "sync_session");
    assert_eq!(sync.fields["messages"], snapshot["messages"]);
    for kind in ["session_init", "context_stats"] {
        assert_eq!(next(&mut replay).await.unwrap().kind, kind);
    }
    assert_eq!(
        post(
            &restarted,
            "send",
            json!({"session_id":sid,"request_id":"request-two","content":"continued"})
        )
        .await
        .0,
        StatusCode::OK
    );
    assert_eq!(next(&mut replay).await.unwrap().kind, "turn_result");
    assert_eq!(next(&mut replay).await.unwrap().kind, "done");
    cold.shutdown().await.unwrap();
}

#[tokio::test]
async fn composed_send_failure_and_slow_subscription_remain_visible() {
    let fixture = Fixture::new();
    let owner = fixture.sessions();
    let registry = Registry::new();
    let app = routes(owner.clone(), registry.clone());
    let sid = "http-pressure";
    assert_eq!(
        post(&app, "create", json!({"session_id":sid})).await.0,
        StatusCode::OK
    );
    *fixture.store.faults.fail_save.lock().unwrap() = Some(sid.into());
    let (code, error) = post(
        &app,
        "send",
        json!({"session_id":sid,"request_id":"retry-this","content":"rejected metadata"}),
    )
    .await;
    assert_eq!(code, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(error["error"], "service_unavailable");
    assert!(!fixture.root.path().join(sid).join("history.jsonl").exists());
    assert_eq!(
        post(&app, "subscribe", json!({"session_id":sid,"replay":false}))
            .await
            .0,
        StatusCode::OK
    );
    let mut slow = registry.take(sid);
    for kind in ["session_init", "context_stats"] {
        assert_eq!(next(&mut slow).await.unwrap().kind, kind);
    }
    let good_registry = Registry::new();
    let good_app = routes(owner.clone(), good_registry.clone());
    assert_eq!(
        post(
            &good_app,
            "subscribe",
            json!({"session_id":sid,"replay":false,"kinds":["turn_result","done"]})
        )
        .await
        .0,
        StatusCode::OK
    );
    let mut good = good_registry.take(sid);
    for kind in ["session_init", "context_stats"] {
        assert_eq!(next(&mut good).await.unwrap().kind, kind);
    }
    for index in 0..18 {
        let request_id = if index == 0 {
            "retry-this".to_owned()
        } else {
            format!("accepted-{index}")
        };
        let content = if index == 0 {
            "x".repeat(4 * 1024 * 1024 + 17)
        } else {
            "turn".into()
        };
        assert_eq!(
            post(
                &app,
                "send",
                json!({"session_id":sid,"request_id":request_id,"content":content})
            )
            .await
            .0,
            StatusCode::OK
        );
        assert_eq!(next(&mut good).await.unwrap().kind, "turn_result");
        let done = next(&mut good).await.unwrap();
        assert_eq!(done.kind, "done");
        assert_eq!(done.request_id, request_id);
    }
    for index in 0..18 {
        let expected = if index == 0 {
            "retry-this".to_owned()
        } else {
            format!("accepted-{index}")
        };
        assert_eq!(take(&mut slow, "delivered").await.request_id, expected);
        assert_eq!(
            take(&mut slow, "user_message_queued").await.request_id,
            expected
        );
        assert_eq!(take(&mut slow, "done").await.request_id, expected);
    }
    drop(slow);
    assert_eq!(
        post(&good_app, "unsubscribe", json!({"session_id":sid}))
            .await
            .0,
        StatusCode::OK
    );
    drop(good);
    assert_eq!(
        post(&app, "release", json!({"session_id":sid})).await.0,
        StatusCode::OK
    );
    owner.shutdown().await.unwrap();
}

#[tokio::test]
async fn composed_cancel_preserves_committing_input_and_list_delta() {
    let fixture = Fixture::new();
    let owner = fixture.sessions();
    let registry = Registry::new();
    let app = routes(owner.clone(), registry.clone());
    let sid = "http-cancel";
    assert_eq!(
        post(&app, "create", json!({"session_id":sid})).await.0,
        StatusCode::OK
    );
    let (code, snapshot) = post(
        &app,
        "list/subscribe",
        json!({"generation":1,"token":"01234567890123456789012345678901"}),
    )
    .await;
    assert_eq!(code, StatusCode::OK);
    assert_eq!(snapshot["seq"], 0);
    let mut list = registry.list.lock().unwrap().take().unwrap().1;
    assert_eq!(
        post(
            &app,
            "subscribe",
            json!({"session_id":sid,"replay":false,"kinds":["done"]})
        )
        .await
        .0,
        StatusCode::OK
    );
    let mut sub = registry.take(sid);
    *fixture.store.faults.slow_save.lock().unwrap() = Some(sid.into());
    let disconnected = tokio::spawn({
        let app = app.clone();
        async move {
            post(
                &app,
                "send",
                json!({"session_id":sid,"request_id":"committing","content":"kept"}),
            )
            .await
        }
    });
    fixture.store.faults.entered.notified().await;
    disconnected.abort();
    assert!(disconnected.await.unwrap_err().is_cancelled());
    fixture.store.faults.release.notify_one();
    let done = take(&mut sub, "done").await;
    assert_eq!(done.request_id, "committing");
    let delta = tokio::time::timeout(Duration::from_secs(5), list.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(delta["type"], "session_list_changed");
    assert_eq!(delta["generation"], 1);
    assert_eq!(delta["seq"], 1);
    assert_eq!(delta["upsert"][0]["name"], "kept");
    assert_eq!(
        get(&app, "get?session_id=http-cancel").await.1["messages"][0]["content"],
        "kept"
    );
    owner.shutdown().await.unwrap();
}

#[derive(Default)]
struct SlowWake {
    started: Notify,
    release: Notify,
    first: AtomicBool,
    rejected: AtomicUsize,
    completed: Mutex<Vec<WakeSignal>>,
}

#[async_trait]
impl WakeEvents for SlowWake {
    async fn accept(&self, signal: WakeSignal, cancel: &CancellationToken) -> Result<()> {
        if !self.first.swap(true, Ordering::Relaxed) {
            self.started.notify_one();
            tokio::select! {
                () = self.release.notified() => {},
                () = cancel.cancelled() => return Err(error(ErrorKind::Cancelled,"wake cancelled before receipt")),
            }
        }
        self.completed.lock().unwrap().push(signal);
        Ok(())
    }
    fn report_rejected_ask(&self, _: &str) -> Result<()> {
        self.rejected.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }
    async fn cancel_for_session(&self, _: &str, _: &CancellationToken) -> Result<usize> {
        Ok(0)
    }
}

#[tokio::test]
async fn composed_wake_retains_terminal_under_pressure_and_past_five_seconds() {
    let fixture = Fixture::new();
    let wake = Arc::new(SlowWake::default());
    let owner = fixture.sessions_with_wake(wake.clone());
    let registry = Registry::new();
    let app = routes(owner.clone(), registry.clone());
    let sid = "http-wake";
    assert_eq!(
        post(&app, "create", json!({"session_id":sid})).await.0,
        StatusCode::OK
    );
    let live = owner.core.live(sid).unwrap();
    let ask = |index| {
        event(
            sid,
            "ask-wake",
            "ask",
            object(
                json!({"tool_call_id":format!("ask-{index}"),"questions":[{"text":"original"}]}),
            ),
            true,
        )
    };
    live.bus.publish(Audience::Session, ask(0)).unwrap();
    wake.started.notified().await;
    for index in 1..=40 {
        live.bus.publish(Audience::Session, ask(index)).unwrap();
    }
    assert!(live.state.lock().unwrap().asks.contains("ask-40"));
    assert_eq!(wake.rejected.load(Ordering::Relaxed), 0);
    assert_eq!(
        post(
            &app,
            "subscribe",
            json!({"session_id":sid,"replay":false,"kinds":["done","notice"]})
        )
        .await
        .0,
        StatusCode::OK
    );
    let mut sub = registry.take(sid);
    assert_eq!(
        post(
            &app,
            "send",
            json!({"session_id":sid,"request_id":"retained","content":"do work"})
        )
        .await
        .0,
        StatusCode::OK
    );
    assert_eq!(take(&mut sub, "done").await.request_id, "retained");
    assert_eq!(
        get(&app, "status?session_id=http-wake").await.1["last_turn_subtype"],
        "success"
    );
    // The warning threshold must neither cancel the first delivery nor emit a failure on the wire.
    assert!(
        tokio::time::timeout(Duration::from_millis(5150), sub.events.next())
            .await
            .is_err()
    );
    assert!(wake.completed.lock().unwrap().is_empty());
    assert_eq!(
        owner
            .wake_state(sid, &CancellationToken::new())
            .await
            .unwrap(),
        crate::boundary::services::WakeSessionState::Live {
            will_run_again: true
        }
    );
    wake.release.notify_one();
    tokio::time::timeout(Duration::from_secs(5), owner.shutdown())
        .await
        .unwrap()
        .unwrap();
    let signals = wake.completed.lock().unwrap();
    assert_eq!(signals.len(), 42);
    for (index, signal) in signals[..41].iter().enumerate() {
        let WakeSignal::Ask(ask) = signal else {
            panic!("expected Ask {index}")
        };
        assert_eq!(ask.fields["tool_call_id"], format!("ask-{index}"));
        assert_eq!(ask.fields["questions"][0]["text"], "original");
    }
    let WakeSignal::TurnResult(last) = &signals[41] else {
        panic!("terminal wake was not handed off");
    };
    assert_eq!(last.request_id, "retained");
    assert_eq!(last.fields["result"], "reply ✓");
}

#[tokio::test]
async fn composed_shutdown_cancels_stalled_wake_admission_and_drains_original_queue() {
    let fixture = Fixture::new();
    let wake = Arc::new(SlowWake::default());
    let owner = fixture.sessions_with_wake(wake.clone());
    let registry = Registry::new();
    let app = routes(owner.clone(), registry.clone());
    for sid in ["stalled", "peer"] {
        assert_eq!(
            post(&app, "create", json!({"session_id":sid})).await.0,
            StatusCode::OK
        );
        assert_eq!(
            post(&app, "subscribe", json!({"session_id":sid,"replay":false}))
                .await
                .0,
            StatusCode::OK
        );
    }
    let live = owner.core.live("stalled").unwrap();
    for i in 0..=40 {
        live.bus
            .publish(
                Audience::Session,
                event(
                    "stalled",
                    "ask",
                    "ask",
                    object(json!({"tool_call_id":format!("ask-{i}")})),
                    true,
                ),
            )
            .unwrap();
        if i == 0 {
            tokio::time::timeout(Duration::from_secs(2), wake.started.notified())
                .await
                .unwrap();
        }
    }
    let mut stalled = registry.take("stalled");
    let mut peer = registry.take("peer");
    for sid in ["stalled", "peer"] {
        assert_eq!(
            post(
                &app,
                "send",
                json!({"session_id":sid,"request_id":sid,"content":"work"})
            )
            .await
            .0,
            StatusCode::OK
        );
    }
    assert_eq!(take(&mut peer, "done").await.request_id, "peer");
    assert_eq!(take(&mut stalled, "done").await.request_id, "stalled");
    let shutdown = tokio::time::timeout(Duration::from_secs(8), owner.shutdown());
    let notice = async {
        loop {
            let event = stalled.events.next().await.unwrap().unwrap();
            if event.kind == "notice" {
                break event;
            }
        }
    };
    let (shutdown, notice) = tokio::join!(
        shutdown,
        tokio::time::timeout(Duration::from_secs(8), notice)
    );
    assert_eq!(shutdown.unwrap().unwrap_err().kind, ErrorKind::Cancelled);
    assert!(
        notice.unwrap().fields["message"]
            .as_str()
            .unwrap()
            .contains("ask for ask")
    );
    let signals = wake.completed.lock().unwrap();
    assert!(signals.iter().any(|signal| matches!(signal,WakeSignal::TurnResult(event) if event.request_id == "stalled" && event.fields["result"] == "reply ✓")));
    assert!(signals.iter().any(
        |signal| matches!(signal,WakeSignal::TurnResult(event) if event.request_id == "peer")
    ));
}

#[tokio::test]
async fn composed_rewind_refreshes_after_cancelled_http_and_recomputes_cold_stats() {
    let f = Fixture::new();
    let registry = Registry::new();
    let owner = f.sessions();
    let app = routes(owner.clone(), registry.clone());
    let sid = "rewind-cancel";
    assert_eq!(
        post(&app, "create", json!({"session_id":sid})).await.0,
        StatusCode::OK
    );
    assert_eq!(
        post(&app, "subscribe", json!({"session_id":sid,"replay":false}))
            .await
            .0,
        StatusCode::OK
    );
    let mut watch = registry.take(sid);
    assert_eq!(
        post(
            &app,
            "send",
            json!({"session_id":sid,"request_id":"to-rewind","content":"remove this turn"})
        )
        .await
        .0,
        StatusCode::OK
    );
    take(&mut watch, "done").await;
    owner.shutdown().await.unwrap();
    let restarted = f.sessions();
    let app = routes(restarted.clone(), registry.clone());
    assert_eq!(
        post(&app, "subscribe", json!({"session_id":sid,"replay":true}))
            .await
            .0,
        StatusCode::OK
    );
    let mut watch = registry.take(sid);
    let sync = take(&mut watch, "sync_session").await;
    let target = sync.fields["messages"][0]["uuid"].clone();
    let before = take(&mut watch, "context_stats").await;
    assert_eq!(before.fields["message_count"], 2);
    *f.store.faults.slow_append.lock().unwrap() = Some("rewind".into());
    let pending = tokio::spawn({
        let app = app.clone();
        async move {
            post(
                &app,
                "rewind",
                json!({"session_id":sid,"target_uuid":target}),
            )
            .await
        }
    });
    tokio::time::timeout(Duration::from_secs(5), f.store.faults.entered.notified())
        .await
        .unwrap();
    pending.abort();
    assert!(pending.await.unwrap_err().is_cancelled());
    f.store.faults.release.notify_one();
    let after = take(&mut watch, "context_stats").await;
    assert_eq!(after.fields["message_count"], 1);
    let sync = take(&mut watch, "sync_session").await;
    assert_eq!(sync.fields["draft"], "remove this turn");
    assert!(
        !sync.fields["messages"]
            .as_array()
            .unwrap()
            .iter()
            .any(|message| message["role"] == "user")
    );
    restarted.shutdown().await.unwrap();
}

pub(super) mod wire;
