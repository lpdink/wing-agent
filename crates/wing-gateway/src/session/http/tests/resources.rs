use std::future::Future;

use futures_util::SinkExt;
use tokio::{
    io::{AsyncBufReadExt, BufReader},
    net::TcpSocket,
};
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

use super::*;
use ports::{LARGE_HISTORY_BYTES, LARGE_LIST_BYTES};

async fn entered(
    gate: &Gate,
    request: impl Future<Output = (u16, Value)> + Send + 'static,
) -> JoinHandle<(u16, Value)> {
    let mut request = tokio::spawn(request);
    tokio::select! {
        result = timeout(LIMIT, gate.entered.notified()) => { result.unwrap(); request },
        response = &mut request => panic!("request completed before entering owner: {:?}", response.unwrap()),
    }
}

#[tokio::test]
async fn session_http_reads_same_sid_while_earlier_reads_are_held() {
    assert_concurrent_history(["same"; 5]).await;
}

#[tokio::test]
async fn session_http_reads_distinct_sids_while_earlier_reads_are_held() {
    assert_concurrent_history(["a", "b", "c", "d", "e"]).await;
}

async fn assert_concurrent_history(blocked: [&'static str; 5]) {
    let harness = Harness::new();
    let live = Arc::new(harness.serve().await);
    let mut requests = Vec::new();
    for sid in blocked {
        let gate = Arc::new(Gate::default());
        harness
            .owner
            .get_gates
            .lock()
            .unwrap()
            .push_back(gate.clone());
        let server = live.clone();
        let job = entered(&gate, async move {
            server
                .call(Method::GET, &format!("get?session_id={sid}"), None, None)
                .await
        })
        .await;
        requests.push((job, gate, sid));
    }
    assert_eq!(harness.owner.get_calls.load(Ordering::SeqCst), 5);
    assert_eq!(
        live.call(Method::GET, "status?session_id=working", None, None)
            .await
            .0,
        200
    );
    let update = r#"{"session_id":"working","agent":"default","thinking":true}"#;
    assert_eq!(
        live.call(Method::POST, "update", Some(update), None)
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
    assert_eq!(
        live.call(Method::GET, "get?session_id=ghost", None, None)
            .await
            .0,
        404
    );
    let (abandoned, gate, _) = requests.pop().unwrap();
    let token = gate.request.lock().unwrap().clone().unwrap();
    abandoned.abort();
    assert!(abandoned.await.unwrap_err().is_cancelled());
    timeout(LIMIT, token.cancelled()).await.unwrap();
    for (job, gate, sid) in requests {
        assert!(!job.is_finished());
        gate.release.notify_one();
        let (status, result) = job.await.unwrap();
        assert_eq!(status, 200);
        assert_eq!(result["session_id"], sid);
        assert_eq!(result["messages"], json!([]));
    }
    Arc::try_unwrap(live).ok().unwrap().close().await;
}

#[tokio::test]
async fn session_http_slow_readers_do_not_occupy_history_admission() {
    let harness = Harness::new();
    let live = harness.serve().await;
    let mut readers = Vec::new();
    for _ in 0..2 {
        let socket = TcpSocket::new_v4().unwrap();
        socket.set_recv_buffer_size(8 * 1024).unwrap();
        let mut socket = socket.connect(live.address).await.unwrap();
        socket
            .write_all(
                b"GET /api/session/get?session_id=slow-reader HTTP/1.1\r\nHost: localhost\r\n\r\n",
            )
            .await
            .unwrap();
        let mut reader = BufReader::new(socket);
        let mut line = String::new();
        timeout(LIMIT, reader.read_line(&mut line))
            .await
            .unwrap()
            .unwrap();
        assert!(line.starts_with("HTTP/1.1 200 "), "{line}");
        readers.push(reader);
    }
    assert_eq!(harness.owner.get_calls.load(Ordering::SeqCst), 2);
    let (status, body) = live
        .call(Method::GET, "get?session_id=slow-reader", None, None)
        .await;
    assert_eq!(status, 200, "{}", body["detail"]);
    let value = body["messages"][0]["content"].as_str().unwrap();
    assert_eq!(value.len(), 8 * 1024 * 1024);
    assert!(value.bytes().all(|b| b == b's'));
    assert_eq!(harness.owner.get_calls.load(Ordering::SeqCst), 3);
    drop(readers);
    live.close().await;
}

#[tokio::test]
async fn session_http_asides_do_not_exclude_other_asides_or_mutations() {
    let harness = Harness::new();
    let live = Arc::new(harness.serve().await);
    let mut blocked = Vec::new();
    for index in 0..4 {
        let gate = Arc::new(Gate::default());
        harness
            .owner
            .aside_gates
            .lock()
            .unwrap()
            .push_back(gate.clone());
        let server = live.clone();
        let job = entered(&gate, async move {
            let body = json!({"session_id":"wire-review","request_id":format!("aside-{index}"),"content":format!("question-{index}")}).to_string();
            server.call(Method::POST, "aside", Some(&body), None).await
        }).await;
        blocked.push((job, gate));
    }
    let later = r#"{"session_id":"wire-review","request_id":"later","content":"independent"}"#;
    let (status, answer) = live.call(Method::POST, "aside", Some(later), None).await;
    assert_eq!(status, 200, "{answer}");
    assert_eq!(answer["request_id"], "later");
    assert_eq!(answer["content"], "independent");
    assert_eq!(harness.owner.aside_calls.load(Ordering::SeqCst), 5);
    let fork = r#"{"source_session_id":"wire-review","target_uuid":"current"}"#;
    let rewind = r#"{"session_id":"wire-review","target_uuid":"current"}"#;
    assert_eq!(
        live.call(Method::POST, "fork", Some(fork), None).await,
        (200, json!({"session_id":"forked","draft":""}))
    );
    assert_eq!(
        live.call(Method::POST, "rewind", Some(rewind), None).await,
        (200, json!({"ok":true,"draft":null}))
    );
    assert_eq!(harness.owner.fork_calls.load(Ordering::SeqCst), 1);
    assert_eq!(harness.owner.rewind_calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        live.call(Method::GET, "status?session_id=wire-review", None, None)
            .await
            .0,
        200
    );
    for (index, (job, gate)) in blocked.into_iter().enumerate() {
        assert!(!job.is_finished());
        gate.release.notify_one();
        let (status, result) = job.await.unwrap();
        assert_eq!(status, 200);
        assert_eq!(result["request_id"], format!("aside-{index}"));
        assert_eq!(result["content"], format!("question-{index}"));
    }
    Arc::try_unwrap(live).ok().unwrap().close().await;
}

#[tokio::test]
async fn session_http_reads_and_list_watch_enter_owner_with_other_reads_held() {
    let harness = Harness::new();
    let live = Arc::new(harness.serve().await);
    let mut blocked = Vec::new();
    for _ in 0..5 {
        let gate = Arc::new(Gate::default());
        harness
            .owner
            .list_gates
            .lock()
            .unwrap()
            .push_back(gate.clone());
        let server = live.clone();
        let job = entered(&gate, async move {
            server.call(Method::GET, "list", None, None).await
        })
        .await;
        blocked.push((job, gate));
    }
    assert_eq!(harness.owner.filters.lock().unwrap().len(), 5);
    let watch = json!({"generation":1,"token":TOKEN}).to_string();
    assert_eq!(
        live.call(Method::POST, "list/subscribe", Some(&watch), Some("client"))
            .await,
        (200, json!({"generation":1,"seq":0,"sessions":[]}))
    );
    for path in [
        "branches?session_id=wire-review",
        "info?session_id=wire-review",
        "cache?session_id=wire-review",
        "archive",
    ] {
        assert_eq!(
            live.call(Method::GET, path, None, None).await.0,
            200,
            "{path}"
        );
    }
    for (job, gate) in blocked {
        assert!(!job.is_finished());
        gate.release.notify_one();
        assert_eq!(job.await.unwrap(), (200, json!({"sessions":[]})));
    }
    Arc::try_unwrap(live).ok().unwrap().close().await;
}

#[tokio::test]
async fn session_http_large_history_is_complete() {
    let harness = Harness::new();
    let live = harness.serve().await;
    let (status, history) = live
        .call(Method::GET, "get?session_id=large-history", None, None)
        .await;
    assert_eq!(status, 200, "{}", history["detail"]);
    let content = history["messages"][0]["content"].as_str().unwrap();
    assert_eq!(content.len(), LARGE_HISTORY_BYTES);
    assert!(content.bytes().all(|byte| byte == b'x'));
    live.close().await;
}

#[tokio::test]
async fn session_http_large_list_and_watch_snapshots_are_complete() {
    let harness = Harness::new();
    let live = harness.serve().await;
    harness
        .owner
        .rows
        .lock()
        .unwrap()
        .insert("large-list".to_owned(), 1.0);
    let watch = json!({"generation":1,"token":TOKEN}).to_string();
    for (method, path, body) in [
        (Method::GET, "list", None),
        (Method::POST, "list/subscribe", Some(watch.as_str())),
    ] {
        let (status, snapshot) = live.call(method, path, body, Some("client")).await;
        assert_eq!(status, 200, "{}", snapshot["detail"]);
        assert_eq!(snapshot["sessions"][0]["id"], "large-list");
        let name = snapshot["sessions"][0]["name"].as_str().unwrap();
        assert_eq!(name.len(), LARGE_LIST_BYTES);
        assert!(name.bytes().all(|byte| byte == b'r'));
    }
    live.close().await;
}

type Peer = WebSocketStream<MaybeTlsStream<TcpStream>>;

async fn ws_frame(peer: &mut Peer) -> Value {
    let frame = timeout(LIMIT, peer.next()).await.unwrap().unwrap().unwrap();
    assert!(frame.len() <= 8 * 1024 * 1024, "{}", frame.len());
    serde_json::from_str(frame.to_text().unwrap()).unwrap()
}

async fn assert_large_socket_snapshot(peer: &mut Peer, kind: &str) {
    let first = ws_frame(peer).await;
    assert_eq!(first["type"], "_chunk");
    let count = first["count"].as_u64().unwrap();
    let id = first["id"].clone();
    assert!(count > 1);
    let mut payload = String::new();
    let mut part = first;
    for index in 0..count {
        if index != 0 {
            part = ws_frame(peer).await;
        }
        assert_eq!(part["type"], "_chunk");
        assert_eq!(part["id"], id);
        assert_eq!(part["of_type"], kind);
        assert_eq!(part["index"], index);
        assert_eq!(part["count"], count);
        payload.push_str(part["data"].as_str().unwrap());
    }
    let snapshot: Value = serde_json::from_str(&payload).unwrap();
    assert_eq!(snapshot["type"], kind);
    assert_eq!(snapshot["session_id"], "wire-replay");
    assert_snapshot_content(&snapshot["messages"], LARGE_HISTORY_BYTES);
}

#[tokio::test]
async fn session_http_large_replay_and_refresh_ack_and_keep_wire_order() {
    let owner = Arc::new(Owner::default());
    let (live, mut peer) = websocket_session(&owner).await;
    for replay in [true, false] {
        let body = json!({"session_id":"wire-replay", "replay":replay}).to_string();
        assert_eq!(
            live.call(Method::POST, "subscribe", Some(&body), Some("client"))
                .await,
            (200, json!({"ok":true}))
        );
        if replay {
            assert_large_socket_snapshot(&mut peer, "sync_session").await;
        }
        assert_eq!(ws_frame(&mut peer).await["type"], "session_init");
        assert_eq!(ws_frame(&mut peer).await["type"], "context_stats");
        owner.emit_snapshot("wire-replay", "session_history_refreshed");
        owner.emit("wire-replay", "text");
        assert_large_socket_snapshot(&mut peer, "session_history_refreshed").await;
        assert_eq!(ws_frame(&mut peer).await["type"], "text");
    }
    peer.close(None).await.unwrap();
    live.close().await;
}

fn assert_snapshot_content(messages: &Value, bytes: usize) {
    let content = messages[0]["content"].as_str().unwrap();
    let prefix = content.strip_suffix("界\n\"\\end").unwrap();
    assert_eq!(prefix.len(), bytes);
    assert!(prefix.bytes().all(|byte| byte == b'x'));
}

#[tokio::test]
async fn session_http_passes_large_replay_and_refresh_to_the_registry() {
    let harness = Harness::new();
    let live = harness.serve().await;
    let body = r#"{"session_id":"large-replay","replay":true}"#;
    assert_eq!(
        live.call(Method::POST, "subscribe", Some(body), Some("client"))
            .await,
        (200, json!({"ok":true}))
    );
    let mut events = harness
        .connections
        .take_session("client", "large-replay")
        .unwrap();
    let sync = next(&mut events).await;
    assert_eq!(sync.kind, "sync_session");
    assert_snapshot_content(&sync.fields["messages"], LARGE_HISTORY_BYTES);
    assert_eq!(next(&mut events).await.kind, "session_init");
    assert_eq!(next(&mut events).await.kind, "context_stats");
    harness
        .owner
        .emit_snapshot("large-replay", "session_history_refreshed");
    harness.owner.emit("large-replay", "text");
    let refresh = next(&mut events).await;
    assert_eq!(refresh.kind, "session_history_refreshed");
    assert_snapshot_content(&refresh.fields["messages"], LARGE_HISTORY_BYTES);
    assert_eq!(next(&mut events).await.kind, "text");
    live.close().await;
}

#[tokio::test]
async fn session_http_large_chunked_body_requires_a_json_content_type() {
    let harness = Harness::new();
    let live = harness.serve().await;
    let http = reqwest::Client::builder()
        .no_proxy()
        .timeout(LIMIT)
        .build()
        .unwrap();
    let content = bytes::Bytes::from(vec![b'x'; 16 * 1024 * 1024 + 1]);
    for (mime, expected) in [(None, 422), (Some("application/vnd.wing+json"), 200)] {
        let chunks = [
            Ok::<_, std::io::Error>(bytes::Bytes::from_static(
                b"{\"session_id\":\"wire-review\",\"request_id\":\"chunked\",\"content\":\"",
            )),
            Ok(content.clone()),
            Ok(bytes::Bytes::from_static(b"\"}")),
        ];
        let mut request = http
            .post(format!("http://{}/api/session/send", live.address))
            .body(reqwest::Body::wrap_stream(futures_util::stream::iter(
                chunks,
            )));
        if let Some(mime) = mime {
            request = request.header("content-type", mime);
        }
        let response = request.send().await.unwrap();
        assert_eq!(response.status(), expected);
        let body: Value = response.json().await.unwrap();
        let posts = harness.owner.posts.lock().unwrap();
        if mime.is_none() {
            assert!(posts.is_empty());
            assert_eq!(
                body,
                json!({"error":"validation_error","detail":"Input should be a valid dictionary or object to extract fields from"})
            );
        } else {
            assert_eq!(posts.len(), 1);
            assert_eq!(posts[0].content.as_bytes(), content.as_ref());
            assert_eq!(body, json!({"ok":true,"request_id":"chunked"}));
        }
    }
    live.close().await;
}

#[tokio::test]
async fn session_http_large_invalid_tag_body_returns_every_validation_error() {
    let harness = Harness::new();
    let live = harness.serve().await;
    let input = format!(
        r#"{{"session_id":"wire-review","add":[{}0],"remove":false}}"#,
        "0,".repeat(65_536)
    );
    let (status, body) = live.call(Method::POST, "tag", Some(&input), None).await;
    assert_eq!(status, 422);
    assert_eq!(body["error"], "validation_error");
    let details = body["detail"].as_str().unwrap();
    let (entries, tail) = details.rsplit_once("; ").unwrap();
    assert_eq!(tail, "Input should be a valid list");
    assert!(
        entries
            .split("; ")
            .all(|entry| entry == "Input should be a valid string")
    );
    assert_eq!(entries.split("; ").count(), 65_537);
    live.close().await;
}

#[tokio::test]
async fn session_http_refresh_deduplicates_only_the_committed_tools_over_ws() {
    let owner = Arc::new(Owner::default());
    let (live, mut peer) = websocket_session(&owner).await;
    let body = r#"{"session_id":"refresh","replay":true,"kinds":["session_history_refreshed","tool_result_turn"]}"#;
    assert_eq!(
        live.call(Method::POST, "subscribe", Some(body), Some("client"))
            .await
            .0,
        200
    );
    for kind in ["sync_session", "session_init", "context_stats"] {
        assert_eq!(ws_frame(&mut peer).await["type"], kind);
    }
    let stamp = "2026-01-01T00:00:00.012345";
    owner.emit_with_fields("refresh", "session_history_refreshed", "refresh", json!({"messages":[
        {"role":"assistant","ts":stamp}, {"role":"tool","tool_call_id":"A"}, {"role":"tool","tool_call_id":"B"}
    ]}));
    assert_eq!(
        ws_frame(&mut peer).await["type"],
        "session_history_refreshed"
    );
    owner.emit_with_fields("refresh", "assistant_turn", "paired", json!({"ts":stamp}));
    owner.emit_with_fields(
        "refresh",
        "tool_result_turn",
        "paired",
        json!({"tool_use_id":"A", "content":"already committed"}),
    );
    owner.emit_with_fields(
        "refresh",
        "tool_result_turn",
        "other",
        json!({"tool_use_id":"A", "content":"another request"}),
    );
    let unrelated = ws_frame(&mut peer).await;
    assert_eq!(unrelated["type"], "tool_result_turn");
    assert_eq!(unrelated["request_id"], "other");
    owner.emit_with_fields(
        "refresh",
        "tool_result_turn",
        "paired",
        json!({"tool_use_id":"A", "content":"second occurrence"}),
    );
    let repeated_id = ws_frame(&mut peer).await;
    assert_eq!(repeated_id["type"], "tool_result_turn");
    assert_eq!(repeated_id["content"], "second occurrence");
    owner.emit_with_fields(
        "refresh",
        "tool_result_turn",
        "paired",
        json!({"tool_use_id":"B", "content":"already committed"}),
    );
    owner.emit_with_fields(
        "refresh",
        "tool_result_turn",
        "paired",
        json!({"tool_use_id":"new", "content":"next event"}),
    );
    assert_eq!(ws_frame(&mut peer).await["tool_use_id"], "new");
    peer.close(None).await.unwrap();
    live.close().await;
}

#[tokio::test]
async fn incompatible_history_refresh_keeps_the_socket_and_its_live_cut() {
    let owner = Arc::new(Owner::default());
    let (live, mut peer) = websocket_session(&owner).await;
    let body = r#"{"session_id":"refresh","replay":true,"kinds":["session_history_refreshed","tool_result_turn"]}"#;
    assert_eq!(
        live.call(Method::POST, "subscribe", Some(body), Some("client"))
            .await
            .0,
        200
    );
    for kind in ["sync_session", "session_init", "context_stats"] {
        assert_eq!(ws_frame(&mut peer).await["type"], kind);
    }
    let stamp = "2026-01-01T00:00:00.012345";
    let mut arguments = Value::Bool(true);
    for _ in 0..254 {
        arguments = Value::Array(vec![arguments]);
    }
    let mut snapshot = json!({"messages":[
        {"role":"assistant","ts":stamp,"tool_calls":[{"arguments":{}}]},
        {"role":"tool","tool_call_id":"A"},
    ]});
    snapshot["messages"][0]["tool_calls"][0]["arguments"]["tree"] = arguments;
    owner.emit_with_fields("refresh", "session_history_refreshed", "refresh", snapshot);
    owner.emit_with_fields("refresh", "assistant_turn", "paired", json!({"ts":stamp}));
    owner.emit_with_fields(
        "refresh",
        "tool_result_turn",
        "paired",
        json!({"tool_use_id":"A","content":"live result"}),
    );
    let live_result = ws_frame(&mut peer).await;
    assert_eq!(live_result["type"], "tool_result_turn");
    assert_eq!(live_result["content"], "live result");
    owner.emit_with_fields(
        "refresh",
        "session_history_refreshed",
        "again",
        json!({"messages":[]}),
    );
    assert_eq!(
        ws_frame(&mut peer).await["type"],
        "session_history_refreshed"
    );
    peer.close(None).await.unwrap();
    live.close().await;
}

async fn websocket_session(owner: &Arc<Owner>) -> (LiveServer, Peer) {
    let (live, _) = websocket_app(owner).await;
    let peer = websocket_peer(&live, "client").await;
    (live, peer)
}

async fn websocket_app(owner: &Arc<Owner>) -> (LiveServer, Arc<crate::platform::ws::Registry>) {
    websocket_app_with(owner, |registry| routes(owner.clone(), registry)).await
}

async fn websocket_app_with(
    owner: &Arc<Owner>,
    session_routes: impl FnOnce(Arc<crate::platform::ws::Registry>) -> Router,
) -> (LiveServer, Arc<crate::platform::ws::Registry>) {
    let (ws, registry) = crate::platform::ws::new(crate::platform::ws::Dependencies {
        authenticate: Arc::new(|_, _| Ok(false)),
        sessions: Some(owner.clone()),
        tool_hosts: None,
    });
    let live = LiveServer::start_app(session_routes(registry.clone()).merge(ws)).await;
    (live, registry)
}

async fn websocket_peer(live: &LiveServer, client_id: &str) -> Peer {
    let (mut peer, _) =
        tokio_tungstenite::connect_async(format!("ws://{}/ws?client_id={client_id}", live.address))
            .await
            .unwrap();
    assert_eq!(ws_frame(&mut peer).await["type"], "connected");
    peer
}

struct WorkPause {
    entered: tokio::sync::oneshot::Receiver<()>,
    release: std::sync::mpsc::Sender<()>,
    returned: tokio::sync::oneshot::Receiver<()>,
}

fn pause_work() -> (WorkPause, Box<dyn FnOnce() + Send>) {
    let (entered, ready) = tokio::sync::oneshot::channel();
    let (release, held) = std::sync::mpsc::channel();
    let (returned, finished) = tokio::sync::oneshot::channel();
    let pause = WorkPause {
        entered: ready,
        release,
        returned: finished,
    };
    (
        pause,
        Box::new(move || {
            entered.send(()).unwrap();
            let _ = held.recv_timeout(LIMIT * 2);
            let _ = returned.send(());
        }),
    )
}

#[tokio::test]
async fn session_http_rebind_cancels_running_refresh_before_old_stream_can_publish() {
    let owner = Arc::new(Owner::default());
    let (refresh, hold) = pause_work();
    let (live, _) = websocket_app_with(&owner, |registry| {
        super::super::router(super::super::HttpState {
            sessions: owner.clone(),
            connections: registry,
            bindings: Default::default(),
            list_reset: Arc::default(),
            before_refresh: Arc::new(std::sync::Mutex::new(Some(hold))),
        })
    })
    .await;
    let mut peer = websocket_peer(&live, "client").await;
    let first = r#"{"session_id":"refresh","replay":true}"#;
    assert_eq!(
        live.call(Method::POST, "subscribe", Some(first), Some("client"))
            .await
            .0,
        200
    );
    for kind in ["sync_session", "session_init", "context_stats"] {
        assert_eq!(ws_frame(&mut peer).await["type"], kind);
    }
    owner.emit_with_fields(
        "refresh",
        "session_history_refreshed",
        "retired",
        json!({"messages":[]}),
    );
    timeout(LIMIT, refresh.entered).await.unwrap().unwrap();
    let mut returned = refresh.returned;
    let replacement = r#"{"session_id":"refresh","replay":false,"kinds":["text"]}"#;
    assert_eq!(
        live.call(Method::POST, "subscribe", Some(replacement), Some("client"))
            .await,
        (200, json!({"ok":true}))
    );
    assert!(owner.subscribe_inputs.lock().unwrap()[0].1.is_cancelled());
    assert!(matches!(
        returned.try_recv(),
        Err(tokio::sync::oneshot::error::TryRecvError::Empty)
    ));
    assert_eq!(ws_frame(&mut peer).await["type"], "session_init");
    assert_eq!(ws_frame(&mut peer).await["type"], "context_stats");
    refresh.release.send(()).unwrap();
    timeout(LIMIT, returned).await.unwrap().unwrap();
    owner.emit("refresh", "text");
    assert_eq!(ws_frame(&mut peer).await["type"], "text");
    peer.close(None).await.unwrap();
    live.close().await;
}

#[tokio::test]
async fn dropping_only_http_during_initial_preparation_keeps_the_active_socket_feed() {
    use crate::boundary::event::ConnectionRegistry;

    let owner = Arc::new(Owner::default());
    let (live, registry) = websocket_app(&owner).await;
    let mut peer = websocket_peer(&live, "client").await;
    let instance = registry.lookup("client").unwrap();
    let first = r#"{"session_id":"refresh","replay":false,"kinds":["text"]}"#;
    assert_eq!(
        live.call(Method::POST, "subscribe", Some(first), Some("client"))
            .await
            .0,
        200
    );
    assert_eq!(ws_frame(&mut peer).await["type"], "session_init");
    assert_eq!(ws_frame(&mut peer).await["type"], "context_stats");

    let (preparation, hold) = pause_work();
    *registry.before_initial_encoding.lock().unwrap() = Some(hold);
    let body = r#"{"session_id":"refresh","replay":true,"kinds":[]}"#;
    let input = format!(
        "POST /api/session/subscribe HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nX-Client-Id: client\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    );
    let mut request = TcpStream::connect(live.address).await.unwrap();
    request.write_all(input.as_bytes()).await.unwrap();
    timeout(LIMIT, preparation.entered).await.unwrap().unwrap();
    let pending = owner.subscribe_inputs.lock().unwrap()[1].1.clone();
    drop(request);
    timeout(LIMIT, pending.cancelled()).await.unwrap();
    assert!(!instance.closed.is_cancelled());
    assert!(!owner.subscribe_inputs.lock().unwrap()[0].1.is_cancelled());
    preparation.release.send(()).unwrap();
    timeout(LIMIT, preparation.returned).await.unwrap().unwrap();
    assert_eq!(registry.lookup("client").unwrap().key, instance.key);
    owner.emit("refresh", "text");
    assert_eq!(ws_frame(&mut peer).await["type"], "text");
    peer.close(None).await.unwrap();
    live.close().await;
}

#[tokio::test]
async fn shutdown_while_preparing_initial_frames_cancels_the_subscription() {
    use crate::boundary::event::ConnectionRegistry;
    use tokio_tungstenite::tungstenite::Message;

    let owner = Arc::new(Owner::default());
    let (live, registry) = websocket_app(&owner).await;
    let live = Arc::new(live);
    let mut peer = websocket_peer(&live, "client").await;
    let terminated = registry
        .termination(&registry.lookup("client").unwrap().key)
        .unwrap();
    let (preparation, hold) = pause_work();
    *registry.before_initial_encoding.lock().unwrap() = Some(hold);
    let request = tokio::spawn({
        let live = live.clone();
        async move {
            let body = r#"{"session_id":"refresh","replay":true}"#;
            live.call(Method::POST, "subscribe", Some(body), Some("client"))
                .await
        }
    });
    timeout(LIMIT, preparation.entered).await.unwrap().unwrap();
    live.stop.cancel();
    let Some(Ok(Message::Close(Some(close)))) = timeout(LIMIT, peer.next()).await.unwrap() else {
        panic!("shutdown must close the socket before sending its uncommitted initial prefix");
    };
    assert_eq!(u16::from(close.code), 1001);
    assert_eq!(timeout(LIMIT, request).await.unwrap().unwrap().0, 400);
    assert!(owner.subscribe_inputs.lock().unwrap()[0].1.is_cancelled());
    timeout(LIMIT, terminated.cancelled()).await.unwrap();
    let mut live = Arc::try_unwrap(live).ok().unwrap();
    assert!(
        timeout(Duration::from_millis(100), live.task.as_mut().unwrap())
            .await
            .is_err()
    );
    preparation.release.send(()).unwrap();
    timeout(LIMIT, preparation.returned).await.unwrap().unwrap();
    live.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn preparing_initial_frames_allows_rebind_and_rejects_disconnected_instances() {
    use crate::boundary::event::ConnectionRegistry;

    let owner = Arc::new(Owner::default());
    let (live, registry) = websocket_app(&owner).await;
    let live = Arc::new(live);
    let mut peer = websocket_peer(&live, "client").await;
    let mut healthy = websocket_peer(&live, "healthy").await;
    let replay = r#"{"session_id":"refresh","replay":true}"#;
    let no_replay = r#"{"session_id":"refresh","replay":false}"#;

    for disconnect in [false, true] {
        let (entered, parked) = tokio::sync::oneshot::channel();
        let (release, held) = std::sync::mpsc::channel::<()>();
        *registry.before_initial_encoding.lock().unwrap() = Some(Box::new(move || {
            entered.send(()).unwrap();
            let _ = held.recv_timeout(LIMIT * 2);
        }));
        let old_instance = registry.lookup("client").unwrap();
        let terminated = registry.termination(&old_instance.key).unwrap();
        let mut pending = tokio::spawn({
            let live = live.clone();
            async move {
                live.call(Method::POST, "subscribe", Some(replay), Some("client"))
                    .await
            }
        });
        timeout(LIMIT, parked).await.unwrap().unwrap();
        assert_eq!(
            live.call(Method::POST, "subscribe", Some(no_replay), Some("healthy"))
                .await,
            (200, json!({"ok":true}))
        );
        assert_eq!(ws_frame(&mut healthy).await["type"], "session_init");
        assert_eq!(ws_frame(&mut healthy).await["type"], "context_stats");
        assert!(!pending.is_finished());

        if disconnect {
            peer.close(None).await.unwrap();
            timeout(LIMIT, old_instance.closed.cancelled())
                .await
                .unwrap();
            assert_eq!(timeout(LIMIT, &mut pending).await.unwrap().unwrap().0, 400);
            timeout(LIMIT, terminated.cancelled()).await.unwrap();
            peer = websocket_peer(&live, "client").await;
            assert_ne!(registry.lookup("client").unwrap().key, old_instance.key);
        }
        assert_eq!(
            live.call(Method::POST, "subscribe", Some(no_replay), Some("client"))
                .await,
            (200, json!({"ok":true}))
        );
        assert_eq!(ws_frame(&mut peer).await["type"], "session_init");
        assert_eq!(ws_frame(&mut peer).await["type"], "context_stats");
        release.send(()).unwrap();
        if !disconnect {
            assert_eq!(timeout(LIMIT, pending).await.unwrap().unwrap().0, 409);
        }
        owner.emit("refresh", "text");
        assert_eq!(ws_frame(&mut peer).await["type"], "text");
        assert_eq!(ws_frame(&mut healthy).await["type"], "text");
    }
    peer.close(None).await.unwrap();
    healthy.close(None).await.unwrap();
    Arc::try_unwrap(live).ok().unwrap().close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn first_replay_above_pending_limit_acks_http_and_recycles_only_its_socket() {
    use crate::boundary::event::ConnectionRegistry;
    use tokio_tungstenite::tungstenite::Message;

    let owner = Arc::new(Owner::default());
    let (live, registry) = websocket_app(&owner).await;
    let mut slow = websocket_peer(&live, "slow").await;
    let mut healthy = websocket_peer(&live, "healthy").await;
    let instance = registry.lookup("slow").unwrap();
    let terminated = registry.termination(&instance.key).unwrap();
    assert_eq!(registry.metrics().pending_bytes, 0);
    let sid = r#"{"session_id":"oversized-replay","replay":false}"#;
    assert_eq!(
        live.call(Method::POST, "subscribe", Some(sid), Some("healthy"))
            .await
            .0,
        200
    );
    assert_eq!(ws_frame(&mut healthy).await["type"], "session_init");
    assert_eq!(ws_frame(&mut healthy).await["type"], "context_stats");
    let oversized = r#"{"session_id":"oversized-replay","replay":true}"#;
    assert_eq!(
        live.call(Method::POST, "subscribe", Some(oversized), Some("slow"))
            .await,
        (200, json!({"ok":true}))
    );
    assert!(instance.closed.is_cancelled());
    assert_eq!(registry.metrics().backlog_exceeded, 1);
    let Some(Ok(Message::Close(Some(close)))) = timeout(LIMIT, slow.next()).await.unwrap() else {
        panic!("the slow socket must receive a Close before any initial chunk");
    };
    assert_eq!(u16::from(close.code), 1013);
    assert_eq!(close.reason, "slow consumer");
    slow.flush().await.unwrap();
    timeout(LIMIT, terminated.cancelled()).await.unwrap();
    owner.emit("oversized-replay", "text");
    assert_eq!(ws_frame(&mut healthy).await["type"], "text");
    assert_eq!(
        live.call(Method::POST, "subscribe", Some(sid), Some("slow"))
            .await
            .0,
        400
    );
    let mut replacement = websocket_peer(&live, "slow").await;
    assert_ne!(registry.lookup("slow").unwrap().key, instance.key);
    assert_eq!(
        live.call(Method::POST, "subscribe", Some(sid), Some("slow"))
            .await
            .0,
        200
    );
    assert_eq!(ws_frame(&mut replacement).await["type"], "session_init");
    assert_eq!(ws_frame(&mut replacement).await["type"], "context_stats");
    replacement.close(None).await.unwrap();
    healthy.close(None).await.unwrap();
    live.close().await;
}

#[tokio::test]
async fn more_than_256_websockets_bind_sessions_through_the_http_gateway() {
    let owner = Arc::new(Owner::default());
    let (live, registry) = websocket_app(&owner).await;
    let mut peers = Vec::new();
    for index in 0..257 {
        peers.push(websocket_peer(&live, &format!("peer-{index}")).await);
    }
    assert_eq!(registry.metrics().visible_clients, 257);
    let body = r#"{"session_id":"refresh","replay":false}"#;
    assert_eq!(
        live.call(Method::POST, "subscribe", Some(body), Some("peer-256"))
            .await
            .0,
        200
    );
    let last = peers.last_mut().unwrap();
    assert_eq!(ws_frame(last).await["type"], "session_init");
    assert_eq!(ws_frame(last).await["type"], "context_stats");
    owner.emit("refresh", "text");
    assert_eq!(ws_frame(last).await["type"], "text");
    drop(peers);
    live.close().await;
}
