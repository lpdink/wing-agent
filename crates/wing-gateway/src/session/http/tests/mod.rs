use std::{
    net::SocketAddr,
    sync::{Arc, atomic::Ordering},
    time::Duration,
};

use axum::{
    Router,
    body::Body as AxumBody,
    http::{Method, Request, StatusCode},
    response::IntoResponse,
};
use futures_util::StreamExt;
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tokio::{
    io::AsyncWriteExt,
    net::{TcpListener, TcpStream},
    task::JoinHandle,
    time::timeout,
};
use tower::ServiceExt;

use super::{routes, wire::Encoder};
use crate::boundary::{CancellationToken, ErrorKind, session::SessionStatus};

mod ports;
use ports::{Gate, Notice, Owner, Registry, TOKEN};

const LIMIT: Duration = Duration::from_secs(5);

struct Harness {
    router: Router,
    owner: Arc<Owner>,
    connections: Arc<Registry>,
}

impl Harness {
    fn new() -> Self {
        let owner = Arc::new(Owner::default());
        let connections = Arc::new(Registry::default());
        for client in ["client", "other", "tool"] {
            connections.connect(client);
        }
        let router = routes(owner.clone(), connections.clone());
        Self {
            router,
            owner,
            connections,
        }
    }

    async fn call(
        &self,
        method: Method,
        path: &str,
        body: Option<Value>,
        client: Option<&str>,
    ) -> (u16, Value) {
        call(self.router.clone(), method, path, body, client).await
    }

    async fn get(&self, path: &str) -> (u16, Value) {
        self.call(Method::GET, path, None, None).await
    }
    async fn post(&self, path: &str, body: Value) -> (u16, Value) {
        self.call(Method::POST, path, Some(body), None).await
    }
    async fn watch(&self, generation: u64) -> (u16, Value) {
        watch(self.router.clone(), "subscribe", generation).await
    }

    async fn serve(&self) -> LiveServer {
        LiveServer::start(self.router.clone()).await
    }
}

struct LiveServer {
    address: SocketAddr,
    stop: CancellationToken,
    task: Option<JoinHandle<std::io::Result<()>>>,
}

impl LiveServer {
    async fn start(router: Router) -> Self {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let address = listener.local_addr().unwrap();
        let stop = CancellationToken::new();
        let task = tokio::spawn(crate::platform::serve(listener, router, stop.clone()));
        Self {
            address,
            stop,
            task: Some(task),
        }
    }
    async fn close(mut self) {
        self.stop.cancel();
        timeout(LIMIT, self.task.as_mut().unwrap())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        self.task.take();
    }

    async fn call(
        &self,
        method: Method,
        path: &str,
        body: Option<&str>,
        client: Option<&str>,
    ) -> (u16, Value) {
        let http = reqwest::Client::builder()
            .no_proxy()
            .timeout(LIMIT)
            .build()
            .unwrap();
        let mut request = http.request(
            method,
            format!("http://{}/api/session/{path}", self.address),
        );
        if let Some(body) = body {
            request = request
                .header("content-type", "application/json")
                .body(body.to_owned());
        }
        if let Some(id) = client {
            request = request.header("x-client-id", id);
        }
        let response = request.send().await.unwrap();
        assert_eq!(
            response.headers().get("content-type").unwrap(),
            "application/json"
        );
        (response.status().as_u16(), response.json().await.unwrap())
    }
}

impl Drop for LiveServer {
    fn drop(&mut self) {
        self.stop.cancel();
        if let Some(task) = &self.task {
            task.abort();
        }
    }
}

async fn call(
    router: Router,
    method: Method,
    path: &str,
    body: Option<Value>,
    client: Option<&str>,
) -> (u16, Value) {
    let mut request = Request::builder()
        .method(method)
        .uri(format!("/api/session/{path}"));
    if let Some(client) = client {
        request = request.header("x-client-id", client);
    }
    let body = body.map(|value| value.to_string()).unwrap_or_default();
    request = request.header("content-type", "application/json");
    send_request(router, request.body(AxumBody::from(body)).unwrap()).await
}

async fn send_request(router: Router, request: Request<AxumBody>) -> (u16, Value) {
    let response = timeout(LIMIT, router.oneshot(request))
        .await
        .unwrap()
        .unwrap();
    let status = response.status().as_u16();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    (
        status,
        serde_json::from_slice(&bytes)
            .unwrap_or_else(|error| panic!("HTTP {status}: {error}; {bytes:?}")),
    )
}

async fn watch(router: Router, action: &str, generation: u64) -> (u16, Value) {
    call(
        router,
        Method::POST,
        &format!("list/{action}"),
        Some(json!({"generation": generation, "token": TOKEN})),
        Some("client"),
    )
    .await
}

async fn next<T>(stream: &mut crate::boundary::ResultStream<T>) -> T {
    timeout(LIMIT, stream.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap()
}

#[tokio::test]
async fn session_http_business_success_and_optionals() {
    let harness = Harness::new();
    let result = harness.post("create", json!({"session_id":"without-template", "thinking":"true", "workspace":"/work", "backend":"preserved", "parent_session_id":"parent", "title":"title", "agent":{"max_turns":"5", "yolo":false, "tools":[], "append_system_prompt":"  first\nsecond  \n"}})).await;
    assert_eq!(
        result,
        (
            200,
            json!({"session_id":"without-template", "template_name":"", "workspace":"/work", "backend":"file", "parent_session_id":"parent", "title":"title"})
        )
    );
    assert_eq!(
        harness
            .post("create", json!({"tags":null, "agent":null}))
            .await
            .1["session_id"],
        "owner-generated"
    );
    {
        let creates = harness.owner.creates.lock().unwrap();
        let supplied = creates.first().unwrap();
        assert_eq!(supplied.thinking, Some(true));
        assert_eq!(supplied.backend.as_deref(), Some("preserved"));
        let agent = supplied.agent.as_ref().unwrap();
        assert_eq!(agent.max_turns, Some(5));
        assert_eq!(agent.append_system_prompt.as_deref(), Some("first\nsecond"));
        assert_eq!(agent.yolo, Some(false));
        assert_eq!(agent.tools.as_deref(), Some([].as_slice()));
        assert!(creates[1].tags.is_empty());
    }
    let resume = harness
        .post(
            "resume",
            json!({"session_id":"without-template", "agent":{"model_id":"new"}}),
        )
        .await;
    assert_eq!(
        resume,
        (
            200,
            json!({"session_id":"without-template", "template_name":null, "workspace":null})
        )
    );
    assert_eq!(
        harness.owner.resumes.lock().unwrap()[0]
            .as_ref()
            .unwrap()
            .model_id
            .as_deref(),
        Some("new")
    );
    let body = json!({"session_id":"wire-review"});
    assert_eq!(
        harness
            .post(
                "fork",
                json!({"source_session_id":"wire-review","target_uuid":"current"})
            )
            .await
            .1["draft"],
        ""
    );
    assert!(
        harness
            .post(
                "fork",
                json!({"source_session_id":"wire-review","target_uuid":"one"})
            )
            .await
            .1["draft"]
            .is_null()
    );
    assert_eq!(
        harness
            .get("get?session_id=unused&session_id=wire-review")
            .await
            .1["messages"],
        json!([])
    );
    assert_eq!(
        harness.get("info?session_id=wire-review").await.1["status"],
        "idle"
    );
    assert_eq!(
        harness.get("branches?session_id=wire-review").await.1["targets"],
        json!([])
    );
    for value in ["idle", "working", "waiting"] {
        let status = harness.get(&format!("status?session_id={value}")).await;
        assert_eq!(
            status,
            (
                200,
                json!({"session_id":value,"status":value,"last_turn_end":null,"last_turn_subtype":null})
            )
        );
    }
    assert_eq!(harness.get("status?session_id=cold").await.0, 404);
    assert_eq!(
        harness.get("cache?session_id=ghost-wire").await.1["forks"],
        json!([])
    );
    assert_eq!(
        harness.get("cache?session_id=archived&limit=200.0").await.0,
        200
    );
    assert_eq!(*harness.owner.limits.lock().unwrap(), [20, 200]);
    assert_eq!(
        harness
            .post(
                "update",
                json!({"session_id":"wire-review", "yolo":false, "thinking":0, "tools":[]})
            )
            .await
            .1,
        json!({"ok":true})
    );
    {
        let updates = harness.owner.updates.lock().unwrap();
        assert_eq!(updates[0].0.request_id.len(), 32);
        assert_eq!(updates[0].1.thinking, Some(false));
        assert_eq!(updates[0].1.yolo, Some(false));
        assert_eq!(updates[0].1.tools.as_deref(), Some([].as_slice()));
    }
    assert_eq!(
        harness
            .post(
                "tag",
                json!({"session_id":"wire-review","add":["Wire"],"remove":null})
            )
            .await
            .1["added"],
        json!(["Wire"])
    );
    assert_eq!(
        harness.post("interrupt", body.clone()).await.1,
        json!({"ok":true})
    );
    assert_eq!(*harness.owner.interrupt.lock().unwrap(), ["wire-review"]);
    assert_eq!(
        harness.post("release", body.clone()).await.1,
        json!({"ok":true,"released":false,"detail":"not loaded"})
    );
    assert_eq!(
        harness
            .post(
                "rewind",
                json!({"session_id":"wire-review","target_uuid":"current"})
            )
            .await
            .1,
        json!({"ok":true,"draft":null})
    );
    assert_eq!(
        harness.post("archive", body.clone()).await.1["archived"],
        true
    );
    assert_eq!(
        harness
            .post(
                "archive",
                json!({"session_id":"wire-review","archived":false})
            )
            .await
            .1["archived"],
        false
    );
    assert_eq!(harness.get("archive").await.1, json!({"sessions":[]}));
    assert_eq!(
        harness.post("compact", body).await.1,
        json!({"ok":true,"original_tokens":100,"compressed_tokens":25})
    );
    let aside = harness
        .post(
            "aside",
            json!({"session_id":"wire-review","content":"aside"}),
        )
        .await
        .1;
    assert!(aside["ok"].as_bool().unwrap());
    assert_eq!(aside["request_id"].as_str().unwrap().len(), 32);
    assert!(aside["cache_expected_tokens"].is_null());
}

#[tokio::test]
async fn session_http_send_identity_ask_and_rollback_projection() {
    let harness = Harness::new();
    let call = harness.call(Method::POST, "send", Some(json!({"session_id":"wire-review","content":"hello", "sender":"wake", "client_id":"fake"})), Some("client")).await;
    assert_eq!(call.0, 200);
    let generated = call.1["request_id"].as_str().unwrap();
    assert_eq!(generated.len(), 32);
    assert_eq!(
        uuid::Uuid::parse_str(generated).unwrap().get_version_num(),
        4
    );
    let reply = harness.post("send", json!({"session_id":"wire-review","content":"", "request_id":"explicit-id", "tool_call_id":"ask-tool", "origin_session_id":"parent", "media":[{"id":"media", "mime":"image/png","bytes":"5","width":1,"height":2,"name":null}]})).await;
    assert_eq!(reply, (200, json!({"ok":true,"request_id":"explicit-id"})));
    for (sid, tool_call_id, status) in [
        ("wire-review", Some("stale"), 400),
        ("write-failure", None, 500),
        ("overloaded", None, 503),
        ("pinned", None, 409),
        ("archived", None, 404),
    ] {
        let response = harness
            .post(
                "send",
                json!({"session_id":sid,"content":"hello","tool_call_id":tool_call_id}),
            )
            .await;
        assert_eq!(response.0, status);
        assert!(response.1.get("ok").is_none());
        if status == 500 {
            assert!(!response.1.to_string().contains("private storage path"));
        }
        if sid == "archived" {
            assert_eq!(response.1["error"], "session_archived");
        }
    }
    let response = harness.post("send", json!({"session_id":"wire-review","content":"","media":[{"id":"m","mime":"image/png","bytes":1,"width":1,"height":1,"name":"é".repeat(256)}]})).await;
    assert_eq!(response.0, 422);
    let posts = harness.owner.posts.lock().unwrap();
    assert_eq!(posts.len(), 2);
    assert_eq!(posts[0].sender, None);
    assert_eq!(posts[0].context.request_id, generated);
    assert_eq!(posts[0].context.client_id, None);
    assert_eq!(posts[1].sender, None);
    assert_eq!(posts[1].tool_call_id.as_deref(), Some("ask-tool"));
    assert_eq!(posts[1].origin_session_id.as_deref(), Some("parent"));
    assert_eq!(posts[1].content, "");
    assert_eq!(posts[1].media[0].bytes, 5);
}

#[tokio::test]
async fn session_http_filters_and_operation_errors() {
    let harness = Harness::new();
    harness
        .owner
        .rows
        .lock()
        .unwrap()
        .insert("visible".to_owned(), 1.5);
    let (status, list) = harness
        .get("list?tag=Wire,%E6%A0%87&status=working,idle,working&parent=a+b&ignored=true")
        .await;
    assert_eq!(status, 200);
    assert_eq!(list["sessions"][0]["id"], "visible");
    assert!(list["sessions"][0].get("sort_time").is_none());
    {
        let filters = harness.owner.filters.lock().unwrap();
        assert_eq!(
            filters[0].statuses.as_deref(),
            Some([SessionStatus::Idle, SessionStatus::Working].as_slice())
        );
        assert_eq!(filters[0].tags, ["Wire", "标"]);
        assert_eq!(filters[0].parent.as_deref(), Some("a b"));
    }
    for (path, status) in [
        ("list?status=idle,", 400),
        ("list?tag=two+words", 400),
        ("list?tag=", 400),
        ("list?parent=", 400),
        ("cache?session_id=wire-review&limit=201", 422),
    ] {
        assert_eq!(harness.get(path).await.0, status, "{path}");
    }
    assert_eq!(
        harness
            .post("archive", json!({"session_id":"write-failure"}))
            .await
            .0,
        409
    );
    assert_eq!(
        harness
            .post(
                "rewind",
                json!({"session_id":"ghost-wire","target_uuid":"current"})
            )
            .await
            .1["detail"],
        "owner could not resolve session"
    );
    assert_eq!(
        harness
            .post("compact", json!({"session_id":"timeout"}))
            .await,
        (
            504,
            json!({"error":"gateway_timeout","detail":"compact timed out (1200s)"})
        )
    );
    assert_eq!(
        harness
            .post("compact", json!({"session_id":"cancelled"}))
            .await
            .0,
        409
    );
    assert_eq!(
        harness
            .post("compact", json!({"session_id":"provider-error"}))
            .await,
        (
            500,
            json!({"error":"internal_error","detail":"compact failed"})
        ),
    );
    assert_eq!(
        harness
            .post("aside", json!({"session_id":"cancelled","content":"q"}))
            .await
            .0,
        409
    );
    harness.owner.io_failure.store(true, Ordering::SeqCst);
    assert_eq!(
        harness.get("list").await,
        (
            503,
            json!({"error":"service_unavailable","detail":"session list temporarily unavailable"})
        )
    );
    assert_eq!(harness.watch(1).await.0, 503);
    assert_eq!(harness.owner.list_changes.receiver_count(), 0);
    assert!(!harness.connections.has_list("client"));
}

#[tokio::test]
async fn session_http_connection_order_filters_lag_and_release() {
    let harness = Harness::new();
    for (client, sid, replay, kinds) in [
        ("client", "alias", true, json!(["done", "done"])),
        ("other", "another", false, json!(null)),
        ("other", "alias", true, json!([])),
    ] {
        assert_eq!(
            harness
                .call(
                    Method::POST,
                    "subscribe",
                    Some(json!({"session_id":sid,"replay":replay,"kinds":kinds})),
                    Some(client)
                )
                .await
                .0,
            200
        );
    }
    let mut slow = harness
        .connections
        .take_session("client", "wire-review")
        .unwrap();
    let mut healthy = harness
        .connections
        .take_session("other", "another")
        .unwrap();
    let mut pinned = harness
        .connections
        .take_session("other", "wire-review")
        .unwrap();
    for kind in ["sync_session", "session_init", "context_stats"] {
        assert_eq!(next(&mut slow).await.kind, kind);
        assert_eq!(next(&mut pinned).await.kind, kind);
    }
    for kind in ["session_init", "context_stats"] {
        assert_eq!(next(&mut healthy).await.kind, kind);
    }
    harness.owner.emit("wire-review", "text");
    harness.owner.emit("wire-review", "done");
    assert_eq!(next(&mut slow).await.kind, "done");
    assert!(
        timeout(Duration::from_millis(30), pinned.next())
            .await
            .is_err()
    );
    for _ in 0..10 {
        harness.owner.emit("wire-review", "done");
    }
    harness.owner.emit("another", "text");
    harness.owner.emit("another", "done");
    assert_eq!(next(&mut healthy).await.kind, "text");
    assert_eq!(next(&mut healthy).await.kind, "done");
    assert_eq!(
        slow.next().await.unwrap().unwrap_err().kind,
        ErrorKind::Lagged
    );
    assert!(slow.next().await.is_none());
    drop(pinned);
    {
        let subs = harness.owner.subscribe_inputs.lock().unwrap();
        assert_eq!(subs[0].0.client_id, "client");
        assert_eq!(subs[0].0.kinds.as_ref().unwrap().len(), 1);
        assert!(subs[0].1.is_cancelled());
        assert!(!subs[1].1.is_cancelled());
        assert!(subs[2].1.is_cancelled());
    }
    drop(healthy);
    assert!(
        harness.owner.subscribe_inputs.lock().unwrap()[1]
            .1
            .is_cancelled()
    );
}

#[tokio::test]
async fn session_http_subscription_races_and_idempotent_unbind() {
    let harness = Harness::new();
    let body = json!({"session_id":"alias"});
    let gate = Arc::new(Gate::default());
    *harness.owner.subscribe_gate.lock().unwrap() = Some(gate.clone());
    let in_flight = tokio::spawn(call(
        harness.router.clone(),
        Method::POST,
        "subscribe",
        Some(body.clone()),
        Some("client"),
    ));
    timeout(LIMIT, gate.entered.notified()).await.unwrap();
    harness.connections.connect("client");
    assert_eq!(in_flight.await.unwrap().0, 400);
    assert!(!harness.connections.has_session("client", "wire-review"));
    assert!(
        harness.owner.subscribe_inputs.lock().unwrap()[0]
            .1
            .is_cancelled()
    );
    harness
        .connections
        .reject_session_bind
        .store(true, Ordering::SeqCst);
    assert_eq!(
        harness
            .call(
                Method::POST,
                "subscribe",
                Some(body.clone()),
                Some("client")
            )
            .await
            .0,
        400
    );
    assert!(
        harness.owner.subscribe_inputs.lock().unwrap()[1]
            .1
            .is_cancelled()
    );
    harness
        .connections
        .reject_session_bind
        .store(false, Ordering::SeqCst);
    assert_eq!(
        harness
            .call(
                Method::POST,
                "subscribe",
                Some(body.clone()),
                Some("client")
            )
            .await
            .0,
        200
    );
    assert_eq!(
        harness
            .call(
                Method::POST,
                "subscribe",
                Some(body.clone()),
                Some("client")
            )
            .await
            .0,
        200
    );
    assert!(
        harness.owner.subscribe_inputs.lock().unwrap()[2]
            .1
            .is_cancelled()
    );
    let gate = Arc::new(Gate::default());
    *harness.owner.resolve_gate.lock().unwrap() = Some(gate.clone());
    let unsubscribe = tokio::spawn(call(
        harness.router.clone(),
        Method::POST,
        "unsubscribe",
        Some(body.clone()),
        Some("client"),
    ));
    timeout(LIMIT, gate.entered.notified()).await.unwrap();
    harness.connections.connect("client");
    assert_eq!(
        harness
            .call(
                Method::POST,
                "subscribe",
                Some(body.clone()),
                Some("client")
            )
            .await
            .0,
        200
    );
    gate.release.notify_one();
    assert_eq!(unsubscribe.await.unwrap().0, 200);
    assert!(harness.connections.has_session("client", "wire-review"));
    harness.owner.io_failure.store(true, Ordering::SeqCst);
    assert_eq!(
        harness
            .call(
                Method::POST,
                "unsubscribe",
                Some(body.clone()),
                Some("client")
            )
            .await
            .0,
        503
    );
    assert!(harness.connections.has_session("client", "wire-review"));
    harness.owner.io_failure.store(false, Ordering::SeqCst);
    for _ in 0..2 {
        assert_eq!(
            harness
                .call(
                    Method::POST,
                    "unsubscribe",
                    Some(body.clone()),
                    Some("client")
                )
                .await
                .0,
            200
        );
    }
    assert!(!harness.connections.has_session("client", "wire-review"));
    assert_eq!(
        harness
            .call(
                Method::POST,
                "subscribe",
                Some(json!({"session_id":"ghost","kinds":["unknown"]})),
                Some("client")
            )
            .await
            .0,
        400
    );
    assert_eq!(
        harness
            .call(
                Method::POST,
                "subscribe",
                Some(json!({"session_id":"ghost"})),
                Some("client")
            )
            .await
            .0,
        404
    );
}

#[tokio::test]
async fn session_http_list_snapshot_delta_reset_and_lag() {
    let harness = Harness::new();
    harness
        .owner
        .rows
        .lock()
        .unwrap()
        .insert("old".to_owned(), 17.5);
    let result = harness.watch(1).await;
    assert_eq!(result.0, 200);
    assert_eq!(result.1["seq"], 0);
    assert_eq!(result.1["sessions"][0]["sort_time"], 17.5);
    assert_eq!(harness.watch(1).await.0, 409);
    let mut frames = harness.connections.take_list("client").unwrap();
    {
        let mut rows = harness.owner.rows.lock().unwrap();
        rows.remove("old");
        rows.insert("new".to_owned(), 18.5);
    }
    let change = |notice| {
        harness.owner.list_changes.send(notice).unwrap();
    };
    for sid in ["old", "new", "new", "never-visible"] {
        change(Notice::Sid(sid.to_owned()));
    }
    change(Notice::Archive);
    let delta = next(&mut frames).await;
    assert_eq!(delta["type"], "session_list_changed");
    assert_eq!(delta["generation"], 1);
    assert_eq!(delta["seq"], 1);
    assert_eq!(delta["upsert"].as_array().unwrap().len(), 1);
    assert_eq!(delta["upsert"][0]["id"], "new");
    assert_eq!(delta["remove"], json!(["old"]));
    assert_eq!(delta["archive_changed"], true);
    change(Notice::Sid("new".to_owned()));
    let delta = next(&mut frames).await;
    assert_eq!(delta["seq"], 2);
    assert!(!delta.contains_key("archive_changed"));
    harness.owner.row_failure.store(true, Ordering::SeqCst);
    change(Notice::Sid("new".to_owned()));
    assert_eq!(
        Value::Object(next(&mut frames).await),
        json!({"type":"session_list_reset","generation":1,"seq":3})
    );
    assert_eq!(harness.owner.list_changes.receiver_count(), 0);
    assert!(frames.next().await.is_none());
    assert_eq!(harness.watch(2).await.0, 200);
    let mut slow = harness.connections.take_list("client").unwrap();
    for _ in 0..15 {
        change(Notice::Archive);
    }
    assert_eq!(next(&mut slow).await["type"], "session_list_reset");
    assert_eq!(harness.watch(3).await.0, 200);
    let mut reset = harness.connections.take_list("client").unwrap();
    change(Notice::Reset);
    assert_eq!(next(&mut reset).await["seq"], 1);
}

#[tokio::test]
async fn session_http_list_generation_replacement_and_scan_fencing() {
    let harness = Harness::new();
    assert_eq!(harness.watch(1).await.0, 200);
    let mut old = harness.connections.take_list("client").unwrap();
    let gate = Arc::new(Gate::default());
    harness
        .owner
        .watch_gates
        .lock()
        .unwrap()
        .push_back(gate.clone());
    let scanning = tokio::spawn(watch(harness.router.clone(), "subscribe", 2));
    timeout(LIMIT, gate.entered.notified()).await.unwrap();
    assert_eq!(harness.watch(2).await.0, 409);
    harness.owner.list_changes.send(Notice::Archive).unwrap();
    assert_eq!(next(&mut old).await["generation"], 1);
    assert_eq!(watch(harness.router.clone(), "unsubscribe", 1).await.0, 200);
    assert_eq!(harness.watch(3).await.0, 200);
    assert_eq!(scanning.await.unwrap().0, 409);
    assert_eq!(watch(harness.router.clone(), "unsubscribe", 2).await.0, 200);
    assert!(harness.connections.has_list("client"));
    assert_eq!(watch(harness.router.clone(), "unsubscribe", 3).await.0, 200);
    assert!(!harness.connections.has_list("client"));
    for (generation, reconnect) in [(4, false), (5, true)] {
        let gate = Arc::new(Gate::default());
        harness
            .owner
            .watch_gates
            .lock()
            .unwrap()
            .push_back(gate.clone());
        let scanning = tokio::spawn(watch(harness.router.clone(), "subscribe", generation));
        timeout(LIMIT, gate.entered.notified()).await.unwrap();
        if reconnect {
            harness.connections.connect("client");
        } else {
            assert_eq!(
                watch(harness.router.clone(), "unsubscribe", generation)
                    .await
                    .0,
                200
            );
        }
        assert_eq!(scanning.await.unwrap().0, 409);
        assert!(!harness.connections.has_list("client"));
    }
    assert_eq!(harness.watch(1).await.0, 200);
}

#[tokio::test]
async fn session_http_real_tcp_disconnect_cancels_only_unadmitted_request() {
    let harness = Harness::new();
    let live = harness.serve().await;
    let mut socket = TcpStream::connect(live.address).await.unwrap();
    let body = r#"{"session_id":"hold","content":"cancel me"}"#;
    let http = format!(
        "POST /api/session/send HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    );
    socket.write_all(http.as_bytes()).await.unwrap();
    timeout(LIMIT, harness.owner.post_entered.notified())
        .await
        .unwrap();
    let token = harness.owner.held_post.lock().unwrap().clone().unwrap();
    let (_, healthy) = live
        .call(
            Method::POST,
            "send",
            Some(r#"{"session_id":"other","content":"healthy"}"#),
            None,
        )
        .await;
    assert_eq!(healthy["ok"], true);
    drop(socket);
    timeout(LIMIT, token.cancelled()).await.unwrap();
    assert_eq!(harness.owner.posts.lock().unwrap().len(), 1);
    live.close().await;
}

#[tokio::test]
async fn session_http_base_wire_differential() {
    let harness = Harness::new();
    let live = harness.serve().await;
    let base: Value = serde_json::from_str(include_str!("base-wire.json")).unwrap();
    let cases = [
        (
            "create",
            "POST",
            "create",
            Some(r#"{"session_id":"wire-review","tags":null}"#),
            None,
            200,
        ),
        (
            "resume",
            "POST",
            "resume",
            Some(r#"{"session_id":"wire-review"}"#),
            None,
            200,
        ),
        (
            "status",
            "GET",
            "status?session_id=wire-review",
            None,
            None,
            200,
        ),
        (
            "cache-low",
            "GET",
            "cache?session_id=wire-review&limit=0",
            None,
            None,
            422,
        ),
        (
            "cache-bad",
            "GET",
            "cache?session_id=wire-review&limit=x",
            None,
            None,
            422,
        ),
        ("no-query", "GET", "status", None, None, 422),
        (
            "invalid-body",
            "POST",
            "resume",
            Some(r#"{"session_id":123}"#),
            None,
            422,
        ),
        (
            "missing-field",
            "POST",
            "send",
            Some(r#"{"session_id":"wire-review"}"#),
            None,
            422,
        ),
        ("invalid-json", "POST", "create", Some("{"), None, 422),
        (
            "missing-client",
            "POST",
            "subscribe",
            Some(r#"{"session_id":"wire-review"}"#),
            None,
            400,
        ),
        (
            "unknown-client",
            "POST",
            "subscribe",
            Some(r#"{"session_id":"wire-review"}"#),
            Some("ghost"),
            400,
        ),
        (
            "idempotent-unbind",
            "POST",
            "unsubscribe",
            Some(r#"{"session_id":"wire-review"}"#),
            Some("ghost"),
            200,
        ),
        (
            "missing",
            "POST",
            "resume",
            Some(r#"{"session_id":"ghost-wire"}"#),
            None,
            404,
        ),
        (
            "fork-missing",
            "POST",
            "fork",
            Some(r#"{"source_session_id":"ghost-wire","target_uuid":"current"}"#),
            None,
            404,
        ),
        (
            "update-empty",
            "POST",
            "update",
            Some(r#"{"session_id":"wire-review"}"#),
            None,
            400,
        ),
        (
            "list-duplicate",
            "GET",
            "list?status=idle&status=working",
            None,
            None,
            400,
        ),
        (
            "list-bad-status",
            "GET",
            "list?status=zzz,aaa",
            None,
            None,
            400,
        ),
        ("list-bad-tag", "GET", "list?tag=-bad", None, None, 400),
        ("list-bad-parent", "GET", "list?parent=..", None, None, 400),
        ("list-empty", "GET", "list", None, None, 200),
        (
            "surrogate-tag",
            "POST",
            "tag",
            Some(r#"{"session_id":"wire-review","add":["\ud800"]}"#),
            None,
            400,
        ),
        (
            "surrogate-agent",
            "POST",
            "create",
            Some(r#"{"agent":{"tools":["\ud800"]}}"#),
            None,
            400,
        ),
        ("method", "GET", "create", None, None, 405),
        (
            "snapshot",
            "POST",
            "list/subscribe",
            Some(r#"{"generation":1,"token":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"}"#),
            Some("client"),
            200,
        ),
        (
            "obsolete",
            "POST",
            "list/subscribe",
            Some(r#"{"generation":1,"token":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"}"#),
            Some("client"),
            409,
        ),
        (
            "generation-low",
            "POST",
            "list/subscribe",
            Some(r#"{"generation":0,"token":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"}"#),
            Some("client"),
            422,
        ),
        (
            "generation-high",
            "POST",
            "list/subscribe",
            Some(r#"{"generation":9007199254740992,"token":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"}"#),
            Some("client"),
            422,
        ),
        (
            "generation-float",
            "POST",
            "list/subscribe",
            Some(r#"{"generation":1.0,"token":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"}"#),
            Some("client"),
            422,
        ),
        (
            "token-invalid",
            "POST",
            "list/subscribe",
            Some(r#"{"generation":1,"token":"short"}"#),
            Some("client"),
            422,
        ),
        (
            "token-wrong",
            "POST",
            "list/subscribe",
            Some(r#"{"generation":1,"token":"00000000000000000000000000000000"}"#),
            Some("client"),
            403,
        ),
        (
            "update",
            "POST",
            "update",
            Some(r#"{"session_id":"wire-review","title":"wire title"}"#),
            None,
            200,
        ),
        (
            "subscribe",
            "POST",
            "subscribe",
            Some(r#"{"session_id":"wire-review","replay":false,"kinds":[]}"#),
            Some("client"),
            200,
        ),
        (
            "unsubscribe",
            "POST",
            "unsubscribe",
            Some(r#"{"session_id":"wire-review"}"#),
            Some("client"),
            200,
        ),
        (
            "list-unbind",
            "POST",
            "list/unsubscribe",
            Some(r#"{"generation":1,"token":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"}"#),
            Some("client"),
            200,
        ),
        (
            "release-cold",
            "POST",
            "release",
            Some(r#"{"session_id":"wire-review"}"#),
            None,
            200,
        ),
        (
            "archive",
            "POST",
            "archive",
            Some(r#"{"session_id":"wire-review"}"#),
            None,
            200,
        ),
        (
            "restore",
            "POST",
            "archive",
            Some(r#"{"session_id":"wire-review","archived":false}"#),
            None,
            200,
        ),
    ];
    for (name, method, path, body, client, status) in cases {
        let (actual, value) = live.call(method.parse().unwrap(), path, body, client).await;
        assert_eq!(actual, status, "{name}: {value}");
        assert_eq!(json!({"status":actual,"body":value}), base[name], "{name}");
    }
    live.close().await;
}

#[tokio::test]
async fn session_http_extension_parent_and_encoding_admission() {
    let harness = Harness::new();
    let token = CancellationToken::new();
    token.cancel();
    let mut request = Request::builder()
        .uri("/api/session/list")
        .body(AxumBody::empty())
        .unwrap();
    request.extensions_mut().insert(token);
    assert_eq!(send_request(harness.router, request).await.0, 503);

    let encoder = Encoder::default();
    let (release, _) = tokio::sync::broadcast::channel::<()>(1);
    let (entered, mut enters) = tokio::sync::mpsc::channel(4);
    let mut jobs = Vec::new();
    for _ in 0..4 {
        let encoder = encoder.clone();
        let mut open = release.subscribe();
        let entered = entered.clone();
        jobs.push(tokio::spawn(async move {
            encoder
                .work(move || {
                    entered.blocking_send(()).unwrap();
                    open.blocking_recv().unwrap();
                })
                .await
                .unwrap();
        }));
    }
    for _ in 0..4 {
        timeout(LIMIT, enters.recv()).await.unwrap().unwrap();
    }
    assert_eq!(
        encoder
            .work(|| ())
            .await
            .unwrap_err()
            .into_response()
            .status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
    release.send(()).unwrap();
    for job in jobs {
        job.await.unwrap();
    }
}

#[tokio::test]
async fn session_http_list_keeps_changes_during_new_snapshot() {
    let harness = Harness::new();
    assert_eq!(harness.watch(1).await.0, 200);
    let mut old = harness.connections.take_list("client").unwrap();
    let gate = Arc::new(Gate::default());
    harness
        .owner
        .watch_gates
        .lock()
        .unwrap()
        .push_back(gate.clone());
    let scanning = tokio::spawn(watch(harness.router.clone(), "subscribe", 2));
    timeout(LIMIT, gate.entered.notified()).await.unwrap();
    harness
        .owner
        .rows
        .lock()
        .unwrap()
        .insert("new".to_owned(), 7.0);
    harness
        .owner
        .list_changes
        .send(Notice::Sid("new".to_owned()))
        .unwrap();
    assert_eq!(next(&mut old).await["upsert"][0]["id"], "new");
    gate.release.notify_one();
    let snapshot = scanning.await.unwrap();
    assert_eq!(
        snapshot,
        (200, json!({"generation":2,"seq":0,"sessions":[]}))
    );
    let mut new = harness.connections.take_list("client").unwrap();
    let frame = next(&mut new).await;
    assert_eq!(frame["seq"], 1);
    assert_eq!(frame["generation"], 2);
    assert_eq!(frame["upsert"][0]["id"], "new");
}

#[tokio::test]
async fn session_http_list_unsubscribe_advances_lower_bound_before_reads() {
    let harness = Harness::new();
    assert_eq!(harness.watch(1).await.0, 200);
    let gate = Arc::new(Gate::default());
    harness
        .owner
        .watch_gates
        .lock()
        .unwrap()
        .push_back(gate.clone());
    let scanning = tokio::spawn(watch(harness.router.clone(), "subscribe", 2));
    timeout(LIMIT, gate.entered.notified()).await.unwrap();
    assert_eq!(watch(harness.router.clone(), "unsubscribe", 2).await.0, 200);
    assert_eq!(scanning.await.unwrap().0, 409);
    assert!(!harness.connections.has_list("client"));
    harness.owner.io_failure.store(true, Ordering::SeqCst);
    for old in [1, 2] {
        assert_eq!(harness.watch(old).await.0, 409);
    }
    assert_eq!(harness.watch(3).await.0, 503);
    harness.owner.io_failure.store(false, Ordering::SeqCst);
    assert_eq!(harness.watch(3).await.0, 200);
    assert_eq!(watch(harness.router.clone(), "unsubscribe", 2).await.0, 200);
    assert!(harness.connections.has_list("client"));
}

#[tokio::test]
async fn session_http_same_connection_unsubscribe_fences_old_binds() {
    let harness = Harness::new();
    for sid in ["wire-review", "alias"] {
        let gate = Arc::new(Gate::default());
        *harness.owner.subscribe_gate.lock().unwrap() = Some(gate.clone());
        let started = tokio::spawn(call(
            harness.router.clone(),
            Method::POST,
            "subscribe",
            Some(json!({"session_id":sid})),
            Some("client"),
        ));
        timeout(LIMIT, gate.entered.notified()).await.unwrap();
        let result = harness
            .call(
                Method::POST,
                "unsubscribe",
                Some(json!({"session_id":"wire-review"})),
                Some("client"),
            )
            .await;
        assert_eq!(result.0, 200);
        gate.release.notify_one();
        assert_eq!(started.await.unwrap().0, 409);
        assert!(!harness.connections.has_session("client", "wire-review"));
        assert!(
            harness
                .owner
                .subscribe_inputs
                .lock()
                .unwrap()
                .last()
                .unwrap()
                .1
                .is_cancelled()
        );
    }
    let gate = Arc::new(Gate::default());
    *harness.owner.resolve_gate.lock().unwrap() = Some(gate.clone());
    let unbind = tokio::spawn(call(
        harness.router.clone(),
        Method::POST,
        "unsubscribe",
        Some(json!({"session_id":"alias"})),
        Some("client"),
    ));
    timeout(LIMIT, gate.entered.notified()).await.unwrap();
    assert_eq!(
        harness
            .call(
                Method::POST,
                "subscribe",
                Some(json!({"session_id":"wire-review"})),
                Some("client")
            )
            .await
            .0,
        200
    );
    gate.release.notify_one();
    assert_eq!(unbind.await.unwrap().0, 200);
    assert!(harness.connections.has_session("client", "wire-review"));
}

#[tokio::test]
async fn session_http_mutating_routes_reserve_response_before_owner_calls() {
    let harness = Harness::new();
    let state = super::HttpState {
        sessions: harness.owner.clone(),
        connections: harness.connections.clone(),
        bindings: super::binding::Connections::default(),
        encoder: Encoder::default(),
        list_reset: Arc::default(),
    };
    let permits: Vec<_> = (0..4)
        .map(|_| state.encoder.reserve_mutation().unwrap())
        .collect();
    let router = super::router(state);
    let cases = [
        (
            "fork",
            json!({"source_session_id":"wire-review","target_uuid":"current"}),
            &harness.owner.fork_calls,
        ),
        (
            "rewind",
            json!({"session_id":"wire-review","target_uuid":"current"}),
            &harness.owner.rewind_calls,
        ),
        (
            "aside",
            json!({"session_id":"wire-review","content":"aside"}),
            &harness.owner.aside_calls,
        ),
    ];
    for (path, body, count) in &cases {
        assert_eq!(
            call(router.clone(), Method::POST, path, Some(body.clone()), None)
                .await
                .0,
            503
        );
        assert_eq!(count.load(Ordering::SeqCst), 0);
    }
    assert_eq!(
        call(
            router.clone(),
            Method::GET,
            "status?session_id=wire-review",
            None,
            None
        )
        .await
        .0,
        200
    );
    drop(permits);
    for (path, body, count) in cases {
        let (status, response) = call(router.clone(), Method::POST, path, Some(body), None).await;
        assert_eq!(status, 200);
        assert_eq!(count.load(Ordering::SeqCst), 1);
        if path == "fork" {
            assert_eq!(response["session_id"], "forked");
        }
    }
}

#[tokio::test]
async fn session_http_send_accepts_long_base_body_and_applies_explicit_bound() {
    let harness = Harness::new();
    let live = harness.serve().await;
    let content = "x".repeat(2 * 1024 * 1024);
    let accepted = json!({"session_id":"wire-review","content":content}).to_string();
    assert_eq!(
        live.call(Method::POST, "send", Some(&accepted), None)
            .await
            .0,
        200
    );
    let rejected =
        json!({"session_id":"wire-review","content":"x".repeat(16 * 1024 * 1024)}).to_string();
    assert_eq!(
        live.call(Method::POST, "send", Some(&rejected), None)
            .await
            .0,
        413
    );
    {
        let posts = harness.owner.posts.lock().unwrap();
        assert_eq!(posts.len(), 1);
        assert_eq!(posts[0].content.len(), content.len());
    }
    live.close().await;
}

#[tokio::test]
async fn session_http_uses_last_duplicate_and_aggregates_validation_in_field_order() {
    let harness = Harness::new();
    let raw = |path: &str, input: &str| {
        Request::builder()
            .method(Method::POST)
            .uri(format!("/api/session/{path}"))
            .header("content-type", "application/json")
            .header("x-client-id", "client")
            .body(AxumBody::from(input.to_owned()))
            .unwrap()
    };
    let (code, _) = send_request(
        harness.router.clone(),
        raw(
            "send",
            r#"{"session_id":"sid","content":false,"content":"take last"}"#,
        ),
    )
    .await;
    assert_eq!(code, 200);
    assert_eq!(harness.owner.posts.lock().unwrap()[0].content, "take last");
    for (path, body, detail) in [
        ("send", "{}", "Field required; Field required"),
        (
            "create",
            r#"{"agent":[],"thinking":"maybe"}"#,
            "Input should be a valid dictionary or object to extract fields from; Input should be a valid boolean, unable to interpret input",
        ),
        (
            "list/subscribe",
            r#"{"token":42,"generation":-4}"#,
            "Input should be greater than or equal to 1; Input should be a valid string",
        ),
    ] {
        assert_eq!(
            send_request(harness.router.clone(), raw(path, body)).await,
            (422, json!({"error":"validation_error","detail":detail}))
        );
    }
    let body = json!({"add":vec![false; 65],"session_id":"sid"});
    let error = harness.post("tag", body).await;
    assert_eq!(error.0, 422);
    assert!(
        error.1["detail"]
            .as_str()
            .unwrap()
            .ends_with("additional validation errors omitted")
    );
}

#[tokio::test]
async fn session_http_reload_cancels_blocked_scan_and_resets_only_the_bound_generation() {
    let owner = Arc::new(Owner::default());
    let (ws, registry) = crate::platform::ws::new(crate::platform::ws::Dependencies {
        authenticate: Arc::new(|_, _| Ok(false)),
        sessions: Some(owner.clone()),
        tool_hosts: None,
    });
    let epoch = Arc::new(std::sync::Mutex::new(CancellationToken::new()));
    let http = super::routes_with_list_reset(owner.clone(), registry, epoch.clone());
    let live = Arc::new(LiveServer::start(http.merge(ws)).await);
    let (mut peer, _) =
        tokio_tungstenite::connect_async(format!("ws://{}/ws?client_id=client", live.address))
            .await
            .unwrap();
    let next_frame = |message: tokio_tungstenite::tungstenite::Message| -> Value {
        serde_json::from_str(message.to_text().unwrap()).unwrap()
    };
    let hello = next_frame(timeout(LIMIT, peer.next()).await.unwrap().unwrap().unwrap());
    assert_eq!(hello["type"], "connected");
    let token = hello["session_list_token"].as_str().unwrap();
    let first = json!({"generation":1,"token":token}).to_string();
    let replacement = json!({"generation":2,"token":token}).to_string();
    owner.rows.lock().unwrap().insert("old".into(), 1.0);
    let original = live
        .call(Method::POST, "list/subscribe", Some(&first), Some("client"))
        .await;
    assert_eq!(original.0, 200);
    assert_eq!(original.1["sessions"][0]["id"], "old");
    let gate = Arc::new(Gate::default());
    owner.watch_gates.lock().unwrap().push_back(gate.clone());
    let pending = tokio::spawn({
        let live = live.clone();
        let replacement = replacement.clone();
        async move {
            live.call(
                Method::POST,
                "list/subscribe",
                Some(&replacement),
                Some("client"),
            )
            .await
        }
    });
    timeout(LIMIT, gate.entered.notified()).await.unwrap();
    {
        let mut rows = owner.rows.lock().unwrap();
        rows.clear();
        rows.insert("new".into(), 2.0);
    }
    std::mem::take(&mut *epoch.lock().unwrap()).cancel();
    assert_eq!(
        timeout(LIMIT, pending).await.unwrap().unwrap(),
        (
            409,
            json!({"error":"error","detail":"session list snapshot invalidated"}),
        )
    );
    assert_eq!(
        next_frame(timeout(LIMIT, peer.next()).await.unwrap().unwrap().unwrap()),
        json!({"type":"session_list_reset","generation":1,"seq":1})
    );
    let resumed = live
        .call(
            Method::POST,
            "list/subscribe",
            Some(&replacement),
            Some("client"),
        )
        .await;
    assert_eq!(resumed.0, 200);
    assert_eq!(resumed.1["sessions"][0]["id"], "new");
    assert_eq!(resumed.1["seq"], 0);
    owner.list_changes.send(Notice::Archive).unwrap();
    let delta = next_frame(timeout(LIMIT, peer.next()).await.unwrap().unwrap().unwrap());
    assert_eq!(delta["type"], "session_list_changed");
    assert_eq!(delta["generation"], 2);
    assert_eq!(delta["seq"], 1);
    assert_eq!(delta["archive_changed"], true);
    peer.close(None).await.unwrap();
    Arc::try_unwrap(live).ok().unwrap().close().await;
}

#[tokio::test]
async fn session_http_read_admission_precedes_owner_and_survives_until_body_drop() {
    let harness = Harness::new();
    let mut jobs = Vec::new();
    let mut gates = Vec::new();
    let refused = (
        503,
        json!({"error":"service_unavailable","detail":"session response encoder is busy"}),
    );
    for sid in ["held", "held", "another", "another"] {
        let gate = Arc::new(Gate::default());
        harness
            .owner
            .get_gates
            .lock()
            .unwrap()
            .push_back(gate.clone());
        let request = Request::builder()
            .uri(format!("/api/session/get?session_id={sid}"))
            .body(AxumBody::empty())
            .unwrap();
        jobs.push(tokio::spawn(harness.router.clone().oneshot(request)));
        timeout(LIMIT, gate.entered.notified()).await.unwrap();
        gates.push(gate);
        if gates.len() == 2 {
            assert_eq!(harness.get("get?session_id=held").await, refused);
            assert_eq!(harness.owner.get_calls.load(Ordering::SeqCst), 2);
        }
    }
    assert_eq!(harness.get("get?session_id=unadmitted").await, refused);
    assert_eq!(harness.owner.get_calls.load(Ordering::SeqCst), 4);
    assert_eq!(harness.get("status?session_id=other").await.0, 200);
    assert_eq!(
        harness
            .post(
                "update",
                json!({"session_id":"working","agent":"default","thinking":true})
            )
            .await
            .0,
        200
    );
    {
        let updates = harness.owner.updates.lock().unwrap();
        assert_eq!(updates[0].0.session_id, "working");
        assert_eq!(updates[0].1.agent.as_deref(), Some("default"));
        assert_eq!(updates[0].1.thinking, Some(true));
    }
    let abandoned = jobs.pop().unwrap();
    abandoned.abort();
    assert!(abandoned.await.unwrap_err().is_cancelled());
    let request = Request::builder()
        .uri("/api/session/get?session_id=accepted")
        .body(AxumBody::empty())
        .unwrap();
    let response = harness.router.clone().oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(harness.get("get?session_id=unadmitted").await, refused);
    drop(response);
    assert_eq!(harness.get("get?session_id=reclaimed").await.0, 200);
    for (job, gate) in jobs.into_iter().zip(gates) {
        gate.release.notify_one();
        assert_eq!(job.await.unwrap().unwrap().status(), StatusCode::OK);
    }
}
