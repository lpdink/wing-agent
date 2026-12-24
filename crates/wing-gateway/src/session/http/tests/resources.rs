use std::future::Future;

use tokio::{
    io::{AsyncBufReadExt, BufReader},
    net::TcpSocket,
};
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

use super::*;
use ports::{LARGE_HISTORY_BYTES, LARGE_LIST_BYTES, WIRE_HISTORY_BYTES};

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
    assert_snapshot_content(&snapshot["messages"], WIRE_HISTORY_BYTES);
}

#[tokio::test]
async fn session_http_large_replay_and_refresh_ack_and_keep_wire_order() {
    let owner = Arc::new(Owner::default());
    let (ws, registry) = crate::platform::ws::new(crate::platform::ws::Dependencies {
        authenticate: Arc::new(|_, _| Ok(false)),
        sessions: Some(owner.clone()),
        tool_hosts: None,
    });
    let live = LiveServer::start(routes(owner.clone(), registry).merge(ws)).await;
    let (mut peer, _) =
        tokio_tungstenite::connect_async(format!("ws://{}/ws?client_id=client", live.address))
            .await
            .unwrap();
    assert_eq!(ws_frame(&mut peer).await["type"], "connected");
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
