use std::net::SocketAddr;

use futures_util::SinkExt;
use tokio::{
    io::{AsyncRead, AsyncWrite},
    net::{TcpListener, TcpStream},
    task::JoinHandle,
    time::timeout,
};
use tokio_tungstenite::{
    MaybeTlsStream, WebSocketStream, connect_async,
    tungstenite::{Message, client::IntoClientRequest},
};

use crate::platform::{self, AccessMode, AuthPolicy, RequestPolicy, ws};

use super::*;

const WAIT: Duration = Duration::from_secs(8);
pub(in crate::session::owner::tests) const ADMIN: &str = "batch3-test-admin";
const TOOL: &str = "batch3-test-tool";
pub(in crate::session::owner::tests) type Peer = WebSocketStream<MaybeTlsStream<TcpStream>>;

pub(in crate::session::owner::tests) struct Gateway {
    address: SocketAddr,
    http: reqwest::Client,
    stop: CancellationToken,
    serving: Option<JoinHandle<std::io::Result<()>>>,
    registry: Arc<ws::Registry>,
}

impl Gateway {
    pub(in crate::session::owner::tests) async fn start(owner: &Arc<Sessions>) -> Self {
        let auth = Arc::new(AuthPolicy::from_effective(&object(json!({"gateway":{"auth":{"enabled":true,"keys":[{"key":ADMIN},{"key":TOOL,"role":"tool_runtime"}]}}}))).unwrap());
        let policy = RequestPolicy::new(
            "127.0.0.1".into(),
            Vec::new(),
            Arc::new(move || Ok(AccessMode::Operational(auth.clone()))),
        );
        let (socket, registry) = ws::new(ws::Dependencies {
            authenticate: policy.ws_authorizer(),
            sessions: Some(owner.clone()),
            tool_hosts: None,
        });
        let stop = CancellationToken::new();
        let http = crate::session::http::owner_routes(owner.clone(), registry.clone());
        let app = platform::app_router(policy, stop.clone(), vec![http, socket]);
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let address = listener.local_addr().unwrap();
        let serving = tokio::spawn(platform::serve(listener, app, stop.clone()));
        let http = reqwest::Client::builder()
            .no_proxy()
            .timeout(WAIT)
            .build()
            .unwrap();
        Self {
            address,
            http,
            stop,
            serving: Some(serving),
            registry,
        }
    }

    pub(in crate::session::owner::tests) async fn connect(
        &self,
        id: &str,
        auth: &str,
    ) -> std::result::Result<Peer, tokio_tungstenite::tungstenite::Error> {
        let mut request = format!("ws://{}/ws?client_id={id}", self.address)
            .into_client_request()
            .unwrap();
        request
            .headers_mut()
            .insert("authorization", format!("Bearer {auth}").parse().unwrap());
        timeout(WAIT, connect_async(request))
            .await
            .unwrap()
            .map(|(peer, _)| peer)
    }

    async fn call(
        &self,
        method: Method,
        route: &str,
        raw: Option<&str>,
        client: &str,
    ) -> (StatusCode, Value) {
        let mut request = self
            .http
            .request(
                method,
                format!("http://{}/api/session/{route}", self.address),
            )
            .bearer_auth(ADMIN)
            .header("x-client-id", client);
        if let Some(body) = raw {
            request = request
                .header("content-type", "application/json")
                .body(body.to_owned());
        }
        let response = request.send().await.unwrap();
        (response.status(), response.json().await.unwrap())
    }

    pub(in crate::session::owner::tests) async fn post(
        &self,
        route: &str,
        body: Value,
        client: &str,
    ) -> (StatusCode, Value) {
        self.call(Method::POST, route, Some(&body.to_string()), client)
            .await
    }

    pub(in crate::session::owner::tests) async fn bind(
        &self,
        client: &str,
        sid: &str,
        replay: bool,
        kinds: Value,
    ) {
        let (status, body) = self
            .post(
                "subscribe",
                json!({"session_id":sid,"replay":replay,"kinds":kinds}),
                client,
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }

    pub(in crate::session::owner::tests) async fn end(mut self) {
        self.stop.cancel();
        timeout(WAIT, self.serving.as_mut().unwrap())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        self.serving.take();
        timeout(WAIT, self.registry.shutdown())
            .await
            .unwrap()
            .unwrap();
    }
}

impl Drop for Gateway {
    fn drop(&mut self) {
        self.stop.cancel();
        if let Some(serving) = self.serving.as_ref() {
            serving.abort();
        }
    }
}

pub(in crate::session::owner::tests) async fn frame<S>(
    peer: &mut WebSocketStream<S>,
    expected: &str,
) -> Value
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let text = timeout(WAIT, async {
        loop {
            match peer.next().await.unwrap().unwrap() {
                Message::Text(text) => break text,
                Message::Ping(_) => peer.flush().await.unwrap(),
                Message::Pong(_) => {}
                message => panic!("unexpected WebSocket message {message:?}"),
            }
        }
    })
    .await
    .unwrap();
    let frame: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(frame["type"], expected, "{frame}");
    frame
}

async fn frame_test_pair() -> (
    WebSocketStream<tokio::io::DuplexStream>,
    WebSocketStream<tokio::io::DuplexStream>,
) {
    use tokio_tungstenite::tungstenite::protocol::Role;
    let (client, server) = tokio::io::duplex(4096);
    (
        WebSocketStream::from_raw_socket(client, Role::Client, None).await,
        WebSocketStream::from_raw_socket(server, Role::Server, None).await,
    )
}

#[tokio::test]
async fn session_wire_frame_replies_to_ping_before_the_business_frame() {
    let (mut peer, mut server) = frame_test_pair().await;
    let payload = b"an exact ping payload".to_vec();
    let exchange = async {
        server
            .send(Message::Pong(b"unsolicited".to_vec().into()))
            .await
            .unwrap();
        server
            .send(Message::Ping(payload.clone().into()))
            .await
            .unwrap();
        assert_eq!(
            server.next().await.unwrap().unwrap(),
            Message::Pong(payload.into())
        );
        server
            .send(Message::Text(
                r#"{"type":"delivered","request_id":"expected"}"#.into(),
            ))
            .await
            .unwrap();
    };
    let (received, ()) = tokio::join!(frame(&mut peer, "delivered"), exchange);
    assert_eq!(received["request_id"], "expected");
}

#[tokio::test]
async fn session_wire_frame_still_rejects_non_business_and_invalid_frames() {
    use futures_util::FutureExt;
    for message in [
        Message::Binary(vec![0].into()),
        Message::Close(None),
        Message::Text(r#"{"type":"error"}"#.into()),
        Message::Text("not-json".into()),
    ] {
        let (mut peer, mut server) = frame_test_pair().await;
        server.send(message).await.unwrap();
        assert!(
            std::panic::AssertUnwindSafe(frame(&mut peer, "delivered"))
                .catch_unwind()
                .await
                .is_err()
        );
    }
    let (mut peer, server) = frame_test_pair().await;
    drop(server);
    assert!(
        std::panic::AssertUnwindSafe(frame(&mut peer, "delivered"))
            .catch_unwind()
            .await
            .is_err()
    );
    let (mut peer, mut server) = frame_test_pair().await;
    server.get_mut().write_all(&[0x83, 0]).await.unwrap();
    assert!(
        std::panic::AssertUnwindSafe(frame(&mut peer, "delivered"))
            .catch_unwind()
            .await
            .is_err()
    );
}

#[tokio::test]
async fn composed_real_registry_list_auth_generation_and_reconnect() {
    let fixture = Fixture::new();
    let owner = fixture.sessions();
    let gateway = Gateway::start(&owner).await;
    assert!(gateway.connect("observer", "invalid").await.is_err());
    let mut watcher = gateway.connect("observer", ADMIN).await.unwrap();
    let hello = frame(&mut watcher, "connected").await;
    assert_eq!(hello["client_id"], "observer");
    let token = hello["session_list_token"].as_str().unwrap();
    let mut tool = gateway.connect("tool-runtime", TOOL).await.unwrap();
    assert!(
        frame(&mut tool, "connected")
            .await
            .get("session_list_token")
            .is_none()
    );
    for (id, token, status) in [
        (
            "observer",
            "00000000000000000000000000000000",
            StatusCode::FORBIDDEN,
        ),
        ("tool-runtime", token, StatusCode::BAD_REQUEST),
    ] {
        assert_eq!(
            gateway
                .post("list/subscribe", json!({"generation":1,"token":token}), id)
                .await
                .0,
            status
        );
    }
    assert_eq!(
        gateway
            .post("unsubscribe", json!({"session_id":"ghost"}), "ghost")
            .await
            .0,
        StatusCode::OK
    );
    assert_eq!(
        gateway
            .post(
                "list/subscribe",
                json!({"generation":1,"token":token}),
                "observer"
            )
            .await
            .1,
        json!({"generation":1,"seq":0,"sessions":[]})
    );
    assert_eq!(
        gateway
            .post(
                "create",
                json!({"session_id":"wire-list","title":"First"}),
                "observer"
            )
            .await
            .0,
        StatusCode::OK
    );
    let first = frame(&mut watcher, "session_list_changed").await;
    assert_eq!(first["seq"], 1);
    assert_eq!(first["upsert"][0]["id"], "wire-list");
    assert_eq!(first["upsert"][0]["name"], "First");
    assert_eq!(
        gateway
            .post(
                "list/unsubscribe",
                json!({"generation":2,"token":token}),
                "observer"
            )
            .await
            .0,
        StatusCode::OK
    );
    assert_eq!(
        gateway
            .post(
                "list/subscribe",
                json!({"generation":2,"token":token}),
                "observer"
            )
            .await
            .0,
        StatusCode::CONFLICT
    );
    let snap = gateway
        .post(
            "list/subscribe",
            json!({"generation":3,"token":token}),
            "observer",
        )
        .await
        .1;
    assert_eq!(snap["seq"], 0);
    assert_eq!(snap["sessions"][0]["name"], "First");
    assert_eq!(
        gateway
            .post(
                "list/unsubscribe",
                json!({"generation":2,"token":token}),
                "observer"
            )
            .await
            .0,
        StatusCode::OK
    );
    assert_eq!(
        gateway
            .post(
                "update",
                json!({"session_id":"wire-list","title":"Second"}),
                "observer"
            )
            .await
            .0,
        StatusCode::OK
    );
    let changed = frame(&mut watcher, "session_list_changed").await;
    assert_eq!(changed["generation"], 3);
    assert_eq!(changed["seq"], 1);
    assert_eq!(changed["upsert"].as_array().unwrap().len(), 1);
    assert_eq!(changed["upsert"][0]["name"], "Second");
    let old = gateway.registry.lookup("observer").unwrap();
    watcher.close(None).await.unwrap();
    timeout(WAIT, old.closed.cancelled()).await.unwrap();
    let mut replacement = timeout(WAIT, async {
        loop {
            match gateway.connect("observer", ADMIN).await {
                Ok(peer) => break peer,
                Err(tokio_tungstenite::tungstenite::Error::Http(response))
                    if response.status() == StatusCode::FORBIDDEN =>
                {
                    tokio::task::yield_now().await
                }
                Err(error) => panic!("reconnect failed: {error}"),
            }
        }
    })
    .await
    .unwrap();
    let next_hello = frame(&mut replacement, "connected").await;
    assert_ne!(next_hello["session_list_token"], token);
    let next = gateway.registry.lookup("observer").unwrap();
    assert_ne!(next.key.instance, old.key.instance);
    assert!(
        gateway
            .registry
            .bind_list(&old.key, 4, Box::pin(futures_util::stream::pending()))
            .is_err()
    );
    let view = gateway
        .post(
            "list/subscribe",
            json!({"generation":1,"token":next_hello["session_list_token"]}),
            "observer",
        )
        .await;
    assert_eq!(view.0, StatusCode::OK);
    assert_eq!(view.1["sessions"][0]["name"], "Second");
    let failure = owner.publish_list_reload(|| Err::<(), _>("configuration publish failed"));
    assert_eq!(failure, Err("configuration publish failed"));
    let changed = gateway
        .post(
            "update",
            json!({"session_id":"wire-list","title":"After failed reload"}),
            "observer",
        )
        .await;
    assert_eq!(changed.0, StatusCode::OK);
    let delta = frame(&mut replacement, "session_list_changed").await;
    assert_eq!(delta["generation"], 1);
    assert_eq!(delta["seq"], 1);
    assert_eq!(delta["upsert"][0]["name"], "After failed reload");
    assert_eq!(
        owner.publish_list_reload(|| Ok::<_, ()>("committed")),
        Ok("committed")
    );
    let reset = frame(&mut replacement, "session_list_reset").await;
    assert_eq!(reset["generation"], 1);
    assert_eq!(reset["seq"], 2);
    assert_eq!(
        gateway
            .post(
                "list/subscribe",
                json!({"generation":1,"token":next_hello["session_list_token"]}),
                "observer"
            )
            .await
            .0,
        StatusCode::CONFLICT
    );
    let resumed = gateway
        .post(
            "list/subscribe",
            json!({"generation":2,"token":next_hello["session_list_token"]}),
            "observer",
        )
        .await;
    assert_eq!(resumed.0, StatusCode::OK);
    assert_eq!(resumed.1["sessions"][0]["name"], "After failed reload");
    gateway.end().await;
    owner.shutdown().await.unwrap();
}

#[tokio::test]
async fn composed_real_registry_replay_pending_cut_and_slow_feed() {
    let fixture = Fixture::new();
    let owner = fixture.sessions();
    let gateway = Gateway::start(&owner).await;
    assert_eq!(
        gateway
            .post(
                "create",
                json!({"session_id":"wire-turn","agent":{"append_system_prompt":"S3 appended"}}),
                "writer"
            )
            .await
            .0,
        StatusCode::OK
    );
    let (_, info) = gateway
        .call(Method::GET, "info?session_id=wire-turn", None, "writer")
        .await;
    assert_eq!(info["system_prompt"], "test system\n\nS3 appended");
    assert_eq!(info["skills_info"], "暂无已加载的 Skills");
    let mut writer = gateway.connect("writer", ADMIN).await.unwrap();
    frame(&mut writer, "connected").await;
    gateway
        .bind("writer", "wire-turn", false, json!(["ask", "done"]))
        .await;
    frame(&mut writer, "session_init").await;
    frame(&mut writer, "context_stats").await;
    assert_eq!(
        gateway
            .post(
                "send",
                json!({"session_id":"wire-turn","content":"ask","request_id":"first"}),
                "writer"
            )
            .await
            .0,
        StatusCode::OK
    );
    assert_eq!(frame(&mut writer, "ask").await["request_id"], "first");
    assert_eq!(
        gateway
            .post(
                "send",
                json!({"session_id":"wire-turn","content":"queued","request_id":"queued"}),
                "writer"
            )
            .await
            .0,
        StatusCode::OK
    );
    let live = owner.core.live("wire-turn").unwrap();
    for (kind, fields) in [
        ("reasoning", json!({"content":"thinking"})),
        (
            "tool_call_stream",
            json!({"tool_call_id":"completed","tool_name":"Read","args_fragment":"{\"path\":\"note.txt\"}"}),
        ),
        (
            "tool_call_stream",
            json!({"tool_call_id":"partial","tool_name":"Read","args_fragment":"{\"path\":"}),
        ),
        (
            "tool_call_stream",
            json!({"tool_call_id":"completed","tool_name":"Read","args_fragment":"","is_final":true}),
        ),
        (
            "tool_call_stream",
            json!({"tool_call_id":"empty-delta","tool_name":"Read","args_fragment":"","is_final":true}),
        ),
        (
            "tool_call",
            json!({"tool_call_id":"empty-delta","tool_name":"Read","tool_args":{"path":"from-start.txt"}}),
        ),
    ] {
        live.bus
            .publish(
                Audience::Session,
                event("wire-turn", "first", kind, object(fields), false),
            )
            .unwrap();
    }
    let mut observer = gateway.connect("read", ADMIN).await.unwrap();
    frame(&mut observer, "connected").await;
    gateway
        .bind(
            "read",
            "wire-turn",
            true,
            json!([
                "ask_settled",
                "turn_result",
                "done",
                "assistant_turn",
                "tool_result_turn"
            ]),
        )
        .await;
    let snap = frame(&mut observer, "sync_session").await;
    assert_eq!(snap["status"], "waiting");
    assert_eq!(
        snap["events"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|event| event["type"] == "ask")
            .count(),
        1
    );
    assert_eq!(snap["messages"][0]["content"], "ask");
    assert_eq!(
        snap["pending_user_messages"][0]["origin_request_id"],
        "queued"
    );
    assert_eq!(snap["uncommitted"]["reasoning_content"], "thinking");
    assert_eq!(
        snap["uncommitted"]["tool_calls"],
        json!([
            {"id":"completed","name":"Read","arguments":{"path":"note.txt"}},
            {"id":"empty-delta","name":"Read","arguments":{"path":"from-start.txt"}}
        ])
    );
    assert_eq!(
        snap["uncommitted_tools"],
        json!([{"tool_call_id":"partial","tool_name":"Read","args_fragment":"{\"path\":"}])
    );
    assert_eq!(snap["usage"]["user_messages"], 1);
    frame(&mut observer, "session_init").await;
    frame(&mut observer, "context_stats").await;
    let tip = live.state.lock().unwrap().tip.clone().unwrap();
    let blocks = json!([{"type":"text","text":"already persisted"},{"type":"tool_use","id":"completed","name":"Read","input":{"path":"note.txt"}}]);
    let committed_rows = [
        object(
            json!({"role":"assistant","uuid":"history-assistant","parent_uuid":tip,"content_blocks":blocks,"ts":17.25}),
        ),
        object(
            json!({"role":"tool","uuid":"history-tool","parent_uuid":"history-assistant","tool_call_id":"completed","content":"committed tool"}),
        ),
    ];
    let post_commit = [
        event(
            "wire-turn",
            "first",
            "assistant_turn",
            object(json!({"content_blocks":blocks,"ts":17.25})),
            true,
        ),
        event(
            "wire-turn",
            "first",
            "tool_result_turn",
            object(json!({"tool_use_id":"completed","content":"committed tool"})),
            true,
        ),
    ];
    live.log
        .append(committed_rows.into(), &fixture.cancel)
        .await
        .unwrap();
    let mut after_commit = gateway.connect("committed", ADMIN).await.unwrap();
    frame(&mut after_commit, "connected").await;
    gateway
        .bind(
            "committed",
            "wire-turn",
            true,
            json!(["tool_result_turn", "done"]),
        )
        .await;
    let committed = frame(&mut after_commit, "sync_session").await;
    assert!(committed.get("uncommitted").is_none());
    assert_eq!(committed["messages"][1]["uuid"], "history-assistant");
    assert_eq!(committed["messages"][1]["content"], "already persisted");
    assert_eq!(committed["messages"][2]["content"], "committed tool");
    frame(&mut after_commit, "session_init").await;
    frame(&mut after_commit, "context_stats").await;
    for event in post_commit {
        let kind = event.kind.clone();
        live.bus.publish(Audience::Session, event).unwrap();
        assert_eq!(frame(&mut observer, &kind).await["request_id"], "first");
    }
    assert_eq!(
        gateway
            .post(
                "send",
                json!({"session_id":"wire-turn","content":"answer","tool_call_id":"ask-1"}),
                "writer"
            )
            .await
            .0,
        StatusCode::OK
    );
    let settled = frame(&mut observer, "ask_settled").await;
    assert_eq!(settled["answer"], "answer");
    for request in ["first", "queued"] {
        assert_eq!(
            frame(&mut observer, "turn_result").await["request_id"],
            request
        );
        assert_eq!(frame(&mut observer, "done").await["request_id"], request);
    }
    for request in ["first", "queued"] {
        assert_eq!(
            frame(&mut after_commit, "done").await["request_id"],
            request
        );
    }
    let mut slow = gateway.connect("slow", ADMIN).await.unwrap();
    frame(&mut slow, "connected").await;
    gateway
        .bind("slow", "wire-turn", false, json!(["text"]))
        .await;
    frame(&mut slow, "session_init").await;
    frame(&mut slow, "context_stats").await;
    for index in 0..150 {
        live.bus
            .publish(
                Audience::Session,
                event(
                    "wire-turn",
                    "burst",
                    "text",
                    object(json!({"content":format!("burst-{index}")})),
                    false,
                ),
            )
            .unwrap();
    }
    for index in 0..150 {
        let text = frame(&mut slow, "text").await;
        assert_eq!(text["request_id"], "burst");
        assert_eq!(text["content"], format!("burst-{index}"));
    }
    slow.close(None).await.unwrap();
    assert_eq!(
        gateway
            .post(
                "send",
                json!({"session_id":"wire-turn","content":"healthy","request_id":"after-lag"}),
                "writer"
            )
            .await
            .0,
        StatusCode::OK
    );
    assert_eq!(
        frame(&mut observer, "turn_result").await["request_id"],
        "after-lag"
    );
    assert_eq!(
        frame(&mut observer, "done").await["request_id"],
        "after-lag"
    );
    assert_eq!(
        gateway
            .post("create", json!({"session_id":"unrelated-wire"}), "writer")
            .await
            .0,
        StatusCode::OK
    );
    gateway
        .bind("writer", "unrelated-wire", false, json!(["done"]))
        .await;
    frame(&mut writer, "done").await;
    frame(&mut writer, "done").await;
    frame(&mut writer, "done").await;
    frame(&mut writer, "session_init").await;
    frame(&mut writer, "context_stats").await;
    assert_eq!(
        gateway
            .post("release", json!({"session_id":"wire-turn"}), "read")
            .await
            .0,
        StatusCode::CONFLICT
    );
    for id in ["read", "writer", "committed"] {
        assert_eq!(
            gateway
                .post("unsubscribe", json!({"session_id":"wire-turn"}), id)
                .await
                .0,
            StatusCode::OK
        );
    }
    timeout(WAIT, async {
        while live.bus.subscribers.has_subscribers() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(
        gateway
            .post("release", json!({"session_id":"wire-turn"}), "read")
            .await,
        (
            StatusCode::OK,
            json!({"ok":true,"released":true,"detail":"released"})
        )
    );
    assert_eq!(gateway.post("send", json!({"session_id":"unrelated-wire","request_id":"unrelated-after-release","content":"healthy"}), "writer").await.0, StatusCode::OK);
    assert_eq!(
        frame(&mut writer, "done").await["request_id"],
        "unrelated-after-release"
    );
    gateway.end().await;
    owner.shutdown().await.unwrap();
}

#[tokio::test]
async fn composed_real_registry_matches_base_validation_responses() {
    let fixture = Fixture::new();
    let owner = fixture.sessions();
    let gateway = Gateway::start(&owner).await;
    let mut peer = gateway.connect("observer", ADMIN).await.unwrap();
    frame(&mut peer, "connected").await;
    let (status, response) = gateway.post("send", json!({}), "observer").await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(response["detail"], "Field required; Field required");
    let cases: Vec<Value> = serde_json::from_str(include_str!("base-wire.json")).unwrap();
    for case in &cases {
        let (status, response) = gateway
            .call(
                case["method"].as_str().unwrap().parse().unwrap(),
                case["path"].as_str().unwrap(),
                case["request"].as_str(),
                "observer",
            )
            .await;
        assert_eq!(
            u64::from(status.as_u16()),
            case["status"].as_u64().unwrap(),
            "{case}"
        );
        assert_eq!(response, case["response"], "{}", case["case"]);
        if case["case"] == "duplicate-nested" {
            gateway
                .bind(
                    "observer",
                    "wire-review",
                    false,
                    json!(["delivered", "done"]),
                )
                .await;
            frame(&mut peer, "session_init").await;
            frame(&mut peer, "context_stats").await;
        }
    }
    println!(
        "Compared {} additional real BASE HTTP responses",
        cases.len()
    );
    assert_eq!(
        frame(&mut peer, "delivered").await["request_id"],
        "dup-case"
    );
    assert_eq!(frame(&mut peer, "done").await["request_id"], "dup-case");
    let (_, session) = gateway
        .call(Method::GET, "get?session_id=wire-review", None, "observer")
        .await;
    assert_eq!(session["messages"][0]["content"], "keep");
    assert_eq!(
        session["messages"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|row| row["role"] == "user")
            .count(),
        1
    );
    gateway.end().await;
    owner.shutdown().await.unwrap();
}

#[tokio::test]
async fn composed_native_resources_and_list_io_recovery() {
    const CHILD_ROOT: &str = "WING_S3_HTTP_TEST_ROOT";
    if let Some(root) = std::env::var_os(CHILD_ROOT) {
        native_resources_and_list_io_recovery(PathBuf::from(root)).await;
        return;
    }
    let root = tempfile::tempdir().unwrap();
    let result = tokio::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "session::owner::tests::composed::wire::composed_native_resources_and_list_io_recovery",
            "--nocapture",
        ])
        .env(CHILD_ROOT, root.path())
        .env("HOME", root.path())
        .env("WING_HOME", root.path().join("wing"))
        .env("WING_SESSIONS_PATH", root.path().join("sessions"))
        .env_remove("WING_SESSION_ID")
        .env_remove("WING_MODEL_NAME")
        .env_remove("WING_WORKSPACE")
        .current_dir(root.path())
        .output()
        .await
        .unwrap();
    assert!(
        result.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&result.stdout),
        String::from_utf8_lossy(&result.stderr)
    );
}

async fn native_resources_and_list_io_recovery(root: PathBuf) {
    let config_path = root.join("wing/core/config.yaml");
    std::fs::create_dir_all(config_path.parent().unwrap()).unwrap();
    std::fs::write(&config_path, concat!(
        "providers:\n- name: test\n  base_url: http://127.0.0.1:1/v1\n  api_key: unused\n  models:\n  - name: test-model\n",
        "agents:\n- name: default\n  model: test-model\n  system_prompt: Base\n  tools: ['Read']\n  skills: ['SKILL.md']\n  rules: ['rules.md']\n",
    )).unwrap();
    let rule = root.join("rules.md");
    std::fs::write(&rule, "Read the project notes.").unwrap();
    std::fs::write(
        root.join("SKILL.md"),
        "---\nname: test-skill\ndescription: Loaded summary\n---\n",
    )
    .unwrap();
    let boot = crate::config::boot().await.unwrap();
    let stop = CancellationToken::new();
    let storage = Arc::new(
        crate::storage::open(boot.paths, stop.clone())
            .await
            .unwrap(),
    );
    let ops = crate::services::ops::Ops::new(
        boot.source.clone(),
        storage.db.clone(),
        storage.usage_reads.clone(),
        storage.audit_writer.clone(),
        storage.audit_witness.clone(),
    )
    .unwrap();
    let tools = crate::tools::new(boot.source.clone(), storage.spills.clone()).unwrap();
    let provider = crate::provider::new(boot.source.clone()).unwrap();
    let fixture = Fixture::new();
    let agent = crate::boundary::agent::AgentDependencies {
        config: boot.source,
        provider: provider.port,
        tools: tools.clone(),
        cache: Arc::new(Cache),
        spills: storage.spills.clone(),
    };
    let (services, memory) = crate::session::owner::tests::integrated_services(
        &storage,
        &agent,
        fixture.wake.clone(),
        ops,
        tools.clone(),
    )
    .await;
    let source = crate::config::RuntimeConfigSource::published_for_test(&boot.service);
    let owner = crate::session::new_integrated(storage.clone(), source, agent, services).unwrap();
    let gateway = Gateway::start(&owner).await;
    let client = "observer";
    let mut peer = gateway.connect(client, ADMIN).await.unwrap();
    let hello = frame(&mut peer, "connected").await;
    let link = root.join("sessions/loop");
    std::os::unix::fs::symlink("loop", &link).unwrap();
    let result = gateway
        .post("create", json!({"session_id":"loop"}), client)
        .await;
    assert_eq!(
        result,
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            json!({"error":"internal_error","detail":"Internal Server Error"})
        )
    );
    for route in ["get", "info", "status"] {
        let result = gateway
            .call(
                Method::GET,
                &format!("{route}?session_id=loop"),
                None,
                client,
            )
            .await;
        assert_eq!(
            result,
            (
                StatusCode::NOT_FOUND,
                json!({"error":"not_found","detail":"session not found"})
            )
        );
    }
    assert!(link.is_symlink());
    let (status, empty) = gateway
        .post(
            "create",
            json!({
                "session_id":"blank-append", "agent":{"append_system_prompt":" \n\u{1e}"}
            }),
            client,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{empty}");
    let absent: Value = serde_json::from_slice(
        &std::fs::read(root.join("sessions/blank-append/metadata.json")).unwrap(),
    )
    .unwrap();
    assert!(absent.get("append_system_prompt").is_none(), "{absent}");
    let (status, create) = gateway
        .post(
            "create",
            json!({
                "session_id":"resources", "title":"Resources", "workspace":root,
                "agent":{"append_system_prompt":"\u{1c}  Extra direction  \n\u{1f}"}
            }),
            client,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{create}");
    let (status, info) = gateway
        .call(Method::GET, "info?session_id=resources", None, client)
        .await;
    assert_eq!(status, StatusCode::OK);
    let prompt = info["system_prompt"].as_str().unwrap();
    assert!(
        prompt.starts_with(&format!(
            "Base\n\nExtra direction\n\n{}\n\nRead the project notes.",
            rule.display()
        )),
        "{prompt}"
    );
    assert!(prompt.contains("Loaded summary"));
    assert_eq!(info["tools"], json!(["Read"]));
    assert_eq!(info["skills"], json!(["test-skill"]));
    assert_eq!(info["rules"], json!([rule]));
    assert!(
        info["skills_info"]
            .as_str()
            .unwrap()
            .contains("Loaded summary")
    );
    std::fs::write(&rule, "A change outside the installed request.").unwrap();
    std::fs::remove_file(root.join("SKILL.md")).unwrap();
    gateway
        .bind(
            client,
            "resources",
            true,
            json!(["session_history_refreshed"]),
        )
        .await;
    let sync = frame(&mut peer, "sync_session").await;
    assert_eq!(sync["agent"]["system_prompt"], info["system_prompt"]);
    assert_eq!(sync["agent"]["skills"], info["skills"]);
    assert_eq!(sync["agent"]["rules"], info["rules"]);
    frame(&mut peer, "session_init").await;
    frame(&mut peer, "context_stats").await;
    let live = owner.core.live("resources").unwrap();
    live.bus
        .publish(
            Audience::Session,
            event(
                "resources",
                "refresh",
                "session_history_refreshed",
                Document::new(),
                false,
            ),
        )
        .unwrap();
    let refresh = frame(&mut peer, "session_history_refreshed").await;
    assert_eq!(refresh["agent"], sync["agent"]);
    gateway
        .post("release", json!({"session_id":"resources"}), client)
        .await;
    let result = gateway
        .post(
            "list/subscribe",
            json!({"generation":1,"token":hello["session_list_token"]}),
            client,
        )
        .await;
    assert_eq!(result.0, StatusCode::OK, "{}", result.1);
    assert_eq!(result.1["sessions"][0]["name"], "Resources");
    let metadata = root.join("sessions/resources/metadata.json");
    let saved = metadata.with_extension("bak");
    std::fs::rename(&metadata, &saved).unwrap();
    std::fs::create_dir(&metadata).unwrap();
    let expected = (
        StatusCode::SERVICE_UNAVAILABLE,
        json!({"error":"service_unavailable","detail":"session list temporarily unavailable"}),
    );
    assert_eq!(
        gateway.call(Method::GET, "list", None, client).await,
        expected
    );
    assert_eq!(
        gateway
            .post(
                "list/subscribe",
                json!({"generation":2,"token":hello["session_list_token"]}),
                client
            )
            .await,
        expected
    );
    std::fs::remove_dir(&metadata).unwrap();
    std::fs::rename(saved, metadata).unwrap();
    owner.reset_list_watchers();
    let event = frame(&mut peer, "session_list_reset").await;
    assert_eq!(event["generation"], 1);
    assert_eq!(event["seq"], 1);
    let result = gateway
        .post(
            "list/subscribe",
            json!({"generation":2,"token":hello["session_list_token"]}),
            client,
        )
        .await;
    assert_eq!(result.0, StatusCode::OK);
    assert_eq!(result.1["sessions"][0]["name"], "Resources");
    gateway.end().await;
    owner.shutdown().await.unwrap();
    provider.shutdown.shutdown().await.unwrap();
    memory.shutdown().await.unwrap();
    storage.shutdown.shutdown().await.unwrap();
}

#[tokio::test]
async fn composed_session_long_json_events_preserve_live_order_and_other_sessions() {
    let fixture = Fixture::new();
    let owner = fixture.sessions();
    let gateway = Gateway::start(&owner).await;
    for sid in ["long-input", "other-input"] {
        let (status, response) = gateway
            .post("create", json!({"session_id":sid}), "writer")
            .await;
        assert_eq!(status, StatusCode::OK, "{response}");
    }
    let mut active = gateway.connect("active", ADMIN).await.unwrap();
    let mut other = gateway.connect("other", ADMIN).await.unwrap();
    for peer in [&mut active, &mut other] {
        frame(peer, "connected").await;
    }
    let whitelist = json!([
        "delivered",
        "user_message_queued",
        "user_message_committed",
        "turn_result",
        "done"
    ]);
    gateway
        .bind("active", "long-input", false, whitelist.clone())
        .await;
    gateway
        .bind("other", "other-input", false, json!(["done"]))
        .await;
    for peer in [&mut active, &mut other] {
        frame(peer, "session_init").await;
        frame(peer, "context_stats").await;
    }
    let disconnect = fixture.cancel.child_token();
    let mut slow = owner
        .subscribe(
            SessionSubscription {
                session_id: "long-input".into(),
                client_id: "paused-channel".into(),
                replay: false,
                kinds: Some(["user_message_queued".into()].into_iter().collect()),
            },
            disconnect.clone(),
        )
        .await
        .unwrap();
    assert_eq!(next(&mut slow).await.unwrap().kind, "session_init");
    assert_eq!(next(&mut slow).await.unwrap().kind, "context_stats");
    let ordinary = "a".repeat(3 * 1024 * 1024);
    let escaped = "x\n\0\\\"雪".repeat(256 * 1024);
    for (index, content) in [
        &ordinary, &escaped, &ordinary, &ordinary, &ordinary, &ordinary,
    ]
    .into_iter()
    .enumerate()
    {
        let id = format!("send-{index}");
        assert_eq!(
            gateway
                .post(
                    "send",
                    json!({"session_id":"long-input","request_id":id,"content":content}),
                    "writer"
                )
                .await
                .0,
            StatusCode::OK
        );
        assert_eq!(frame(&mut active, "delivered").await["request_id"], id);
        let queued = frame(&mut active, "user_message_queued").await;
        assert_eq!(queued["request_id"], id);
        assert!(
            queued["content"].as_str() == Some(content),
            "queued message changed"
        );
        for kind in ["user_message_committed", "turn_result", "done"] {
            assert_eq!(frame(&mut active, kind).await["request_id"], id);
        }
        if index == 1 {
            assert_eq!(gateway.post("send", json!({"session_id":"other-input","request_id":"unrelated","content":"healthy"}), "writer").await.0, StatusCode::OK);
            assert_eq!(frame(&mut other, "done").await["request_id"], "unrelated");
        }
    }
    for (index, content) in [
        &ordinary, &escaped, &ordinary, &ordinary, &ordinary, &ordinary,
    ]
    .into_iter()
    .enumerate()
    {
        let queued = next(&mut slow).await.unwrap();
        assert_eq!(queued.kind, "user_message_queued");
        assert_eq!(queued.request_id, format!("send-{index}"));
        assert!(queued.fields["content"].as_str() == Some(content));
    }
    disconnect.cancel();
    assert!(slow.events.next().await.is_none());
    gateway.bind("active", "long-input", false, whitelist).await;
    frame(&mut active, "session_init").await;
    frame(&mut active, "context_stats").await;
    assert_eq!(
        gateway
            .post(
                "send",
                json!({"session_id":"long-input","request_id":"after-rebind","content":"healthy"}),
                "writer"
            )
            .await
            .0,
        StatusCode::OK
    );
    for kind in [
        "delivered",
        "user_message_queued",
        "user_message_committed",
        "turn_result",
        "done",
    ] {
        assert_eq!(frame(&mut active, kind).await["request_id"], "after-rebind");
    }
    let result = gateway
        .call(Method::GET, "get?session_id=long-input", None, "active")
        .await;
    assert_eq!(result.0, StatusCode::OK);
    let messages = result.1["messages"].as_array().unwrap();
    assert!(
        messages
            .iter()
            .any(|row| row["content"].as_str() == Some(escaped.as_str()))
    );
    let mut replay = gateway.connect("replay", ADMIN).await.unwrap();
    frame(&mut replay, "connected").await;
    let result = gateway
        .post(
            "subscribe",
            json!({"session_id":"long-input","replay":true}),
            "replay",
        )
        .await;
    assert_eq!(result.0, StatusCode::OK);
    assert!(
        chunked_frame(&mut replay, "sync_session").await["messages"].as_array() == Some(messages)
    );
    frame(&mut replay, "session_init").await;
    frame(&mut replay, "context_stats").await;
    let mut refresh = gateway.connect("refresh", ADMIN).await.unwrap();
    frame(&mut refresh, "connected").await;
    gateway
        .bind(
            "refresh",
            "long-input",
            false,
            json!(["session_history_refreshed"]),
        )
        .await;
    frame(&mut refresh, "session_init").await;
    frame(&mut refresh, "context_stats").await;
    let live = owner.core.live("long-input").unwrap();
    live.bus
        .publish(
            Audience::Session,
            event(
                "long-input",
                "refresh-large",
                "session_history_refreshed",
                Document::new(),
                false,
            ),
        )
        .unwrap();
    let replay = chunked_frame(&mut refresh, "session_history_refreshed").await;
    assert_eq!(replay["request_id"], "refresh-large");
    assert!(replay["messages"].as_array() == Some(messages));
    assert_eq!(gateway.post("send", json!({"session_id":"long-input","request_id":"after-refresh","content":"still subscribed"}), "writer").await.0, StatusCode::OK);
    for kind in [
        "delivered",
        "user_message_queued",
        "user_message_committed",
        "turn_result",
        "done",
    ] {
        assert_eq!(
            frame(&mut active, kind).await["request_id"],
            "after-refresh"
        );
    }
    gateway.end().await;
    owner.shutdown().await.unwrap();
}

async fn chunked_frame(peer: &mut Peer, expected: &str) -> Value {
    let mut joined = String::new();
    let mut index = 0;
    let mut identity = None;
    loop {
        let message = timeout(WAIT, peer.next()).await.unwrap().unwrap().unwrap();
        let Message::Text(text) = message else {
            panic!("expected a text chunk");
        };
        assert!(text.len() <= 16 * 1024 * 1024);
        let frame: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(frame["type"], "_chunk");
        assert_eq!(frame["of_type"], expected);
        assert_eq!(frame["index"], index);
        let count = frame["count"].as_u64().unwrap();
        assert!((2..=32).contains(&count));
        let key = (frame["id"].as_str().unwrap().to_owned(), count);
        assert_eq!(identity.get_or_insert_with(|| key.clone()), &key);
        joined.push_str(frame["data"].as_str().unwrap());
        index += 1;
        if index == count {
            let event: Value = serde_json::from_str(&joined).unwrap();
            assert_eq!(event["type"], expected);
            return event;
        }
    }
}

#[tokio::test]
async fn missing_rewind_target_preserves_the_public_error_detail() {
    let f = Fixture::new();
    let owner = f.sessions();
    f.create(&owner, "rewind-missing").await;
    let gateway = Gateway::start(&owner).await;
    let (status, body) = gateway
        .post(
            "rewind",
            json!({"session_id":"rewind-missing","target_uuid":"absent"}),
            "caller",
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["detail"], "uuid \"absent\" not found");
    gateway.end().await;
    owner.shutdown().await.unwrap();
}

#[tokio::test]
async fn wire_inbox_accepts_past_64_and_commits_all_inputs_in_ack_order() {
    let f = Fixture::new();
    let owner = f.sessions();
    let gateway = Gateway::start(&owner).await;
    let id = "wire-deep-inbox";
    assert_eq!(
        gateway
            .post("create", json!({"session_id":id}), "writer")
            .await
            .0,
        StatusCode::OK
    );
    let mut peer = gateway.connect("watch", ADMIN).await.unwrap();
    frame(&mut peer, "connected").await;
    gateway
        .bind(
            "watch",
            id,
            false,
            json!([
                "delivered",
                "user_message_queued",
                "ask",
                "ask_settled",
                "turn_result",
                "done"
            ]),
        )
        .await;
    frame(&mut peer, "session_init").await;
    frame(&mut peer, "context_stats").await;
    let send = |rid: String, text: String| {
        gateway.post(
            "send",
            json!({"session_id":id,"request_id":rid,"content":text}),
            "writer",
        )
    };
    assert_eq!(send("hold".into(), "ask".into()).await.0, StatusCode::OK);
    assert_eq!(frame(&mut peer, "delivered").await["request_id"], "hold");
    assert_eq!(
        frame(&mut peer, "user_message_queued").await["request_id"],
        "hold"
    );
    assert_eq!(frame(&mut peer, "ask").await["tool_call_id"], "ask-1");
    let (left, right) = tokio::join!(
        send("same".into(), "shared".into()),
        send("same".into(), "shared".into())
    );
    assert!(matches!(
        (left.0, right.0),
        (StatusCode::OK, StatusCode::BAD_REQUEST) | (StatusCode::BAD_REQUEST, StatusCode::OK)
    ));
    let mut inputs = vec![("same".into(), "shared".into())];
    for n in 0..65 {
        let rid = format!("queued-{n}");
        let content = format!("input-{n} ✓");
        let (status, ack) = send(rid.clone(), content.clone()).await;
        assert_eq!(status, StatusCode::OK, "{ack}");
        assert_eq!(ack["request_id"], rid);
        inputs.push((rid, content));
    }
    for (rid, content) in &inputs {
        assert_eq!(&frame(&mut peer, "delivered").await["request_id"], rid);
        let queued = frame(&mut peer, "user_message_queued").await;
        assert_eq!(&queued["request_id"], rid);
        assert_eq!(&queued["content"], content);
    }
    assert_eq!(gateway.post("send", json!({"session_id":id,"request_id":"answer","content":"continue","tool_call_id":"ask-1"}), "writer").await.0, StatusCode::OK);
    assert_eq!(frame(&mut peer, "delivered").await["request_id"], "answer");
    assert_eq!(frame(&mut peer, "ask_settled").await["answer"], "continue");
    for rid in ["hold", "same"] {
        let result = frame(&mut peer, "turn_result").await;
        assert_eq!(result["request_id"], rid);
        assert_eq!(result["result"], "reply ✓");
        assert_eq!(frame(&mut peer, "done").await["request_id"], rid);
    }
    let history = owner.get(id, &f.cancel).await.unwrap();
    let messages = history["messages"].as_array().unwrap();
    let users: Vec<_> = messages
        .iter()
        .filter(|row| row["role"] == "user")
        .collect();
    assert_eq!(users.len(), 2);
    assert_eq!(users[0]["content"], "ask");
    let expected = inputs
        .into_iter()
        .map(|(_, content)| content)
        .collect::<Vec<_>>()
        .join("\n");
    assert_eq!(users[1]["content"], expected);
    assert_eq!(
        send("same".into(), "already committed".into()).await.0,
        StatusCode::BAD_REQUEST
    );
    peer.close(None).await.unwrap();
    gateway.end().await;
    owner.shutdown().await.unwrap();
}

#[tokio::test]
async fn wire_aside_keeps_its_answer_when_one_observer_generation_disappears() {
    use crate::boundary::event::ConnectionRegistry;
    let f = Fixture::new();
    f.emit_aside_done();
    let owner = f.sessions();
    let gateway = Gateway::start(&owner).await;
    let id = "aside-disconnect";
    f.create(&owner, id).await;
    let mut healthy = gateway.connect("healthy", ADMIN).await.unwrap();
    let mut leaving = gateway.connect("leaving", ADMIN).await.unwrap();
    for (client, peer) in [("healthy", &mut healthy), ("leaving", &mut leaving)] {
        frame(peer, "connected").await;
        gateway.bind(client, id, false, json!(["aside_done"])).await;
        frame(peer, "session_init").await;
        frame(peer, "context_stats").await;
    }
    let departing = gateway.registry.lookup("leaving").unwrap();
    // Stage the stale cut that publication can see before transport detaches the old generation.
    let (_cut, activate) = owner
        .subscribe_session(
            SessionSubscription {
                session_id: id.into(),
                client_id: "leaving".into(),
                replay: false,
                kinds: Some(["aside_done".into()].into_iter().collect()),
            },
            Some((departing.key, None)),
            false,
            f.cancel.child_token(),
        )
        .await
        .unwrap();
    activate();
    leaving.close(None).await.unwrap();
    timeout(WAIT, departing.closed.cancelled()).await.unwrap();
    let content = "complete answer ✓";
    let (status, response) = gateway
        .post(
            "aside",
            json!({"session_id":id,"request_id":"answer","content":content}),
            "writer",
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{response}");
    assert_eq!(response["request_id"], "answer");
    assert_eq!(response["content"], content);
    let terminal = frame(&mut healthy, "aside_done").await;
    assert_eq!(terminal["request_id"], "answer");
    assert_eq!(terminal["content"], content);
    healthy.close(None).await.unwrap();
    gateway.end().await;
    owner.shutdown().await.unwrap();
}
