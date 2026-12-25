use std::{collections::HashMap, net::SocketAddr, sync::Mutex};

use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::{
    net::{TcpListener, TcpStream},
    sync::{Notify, mpsc},
    task::JoinHandle,
    time::{Instant, timeout},
};
use tokio_stream::wrappers::ReceiverStream;
use tokio_tungstenite::{
    MaybeTlsStream, connect_async,
    tungstenite::{Error as WsError, Message, client::IntoClientRequest},
};

use crate::boundary::{
    Document, ErrorKind, GatewayError, ResultStream, Shutdown,
    event::{Audience, ConnectionRegistry, Event, EventSink, EventSubscription},
    message::{InboundMessage, RequestContext},
    session::SessionSubscription,
    tools::{RemoteCall, RemoteResult, RemoteWrite, ToolHostWriter},
};

use super::{
    wire::{Payload, encode, error_frame},
    *,
};

const WAIT: Duration = Duration::from_secs(10);
type Peer = WebSocketStream<MaybeTlsStream<TcpStream>>;

fn fixture() -> Value {
    serde_json::from_str(include_str!("base-wire.json")).unwrap()
}

fn record(kind: &str, session: Option<&str>, text: impl Into<String>) -> Event {
    Event {
        kind: kind.into(),
        session_id: session.map(str::to_owned),
        request_id: "r1".into(),
        uuid: Some("e1".into()),
        created_at: "2026-09-13T05:47:00.000321".parse().unwrap(),
        fields: Document::from_iter([("content".into(), text.into().into())]),
    }
}

fn items<T: Send + 'static>() -> (mpsc::Sender<Result<T>>, ResultStream<T>) {
    let (send, receive) = mpsc::channel(16);
    (send, Box::pin(ReceiverStream::new(receive)))
}

struct Harness {
    address: SocketAddr,
    stop: CancellationToken,
    server: JoinHandle<std::io::Result<()>>,
    registry: Arc<Registry>,
}

impl Harness {
    async fn start(
        limits: Limits,
        sessions: Option<Arc<dyn SessionPort>>,
        tool_hosts: Option<Arc<dyn ToolHosts>>,
    ) -> Self {
        let (router, registry) = with_limits(
            Dependencies {
                authenticate: Arc::new(|headers, _| {
                    match headers
                        .get("origin")
                        .and_then(|header| header.to_str().ok())
                    {
                        None | Some("http://127.0.0.1:5199") => {}
                        _ => return Err(GatewayError::new(ErrorKind::Forbidden, "origin denied")),
                    }
                    match headers
                        .get("x-test-role")
                        .and_then(|role| role.to_str().ok())
                    {
                        None | Some("user") => Ok(false),
                        Some("tool_runtime") => Ok(true),
                        _ => Err(GatewayError::new(ErrorKind::Forbidden, "role denied")),
                    }
                }),
                sessions,
                tool_hosts,
            },
            limits,
            false,
        );
        let router = router.route("/peer", get(|axum::extract::ConnectInfo(peer): axum::extract::ConnectInfo<SocketAddr>| async move {
            peer.to_string()
        }));
        let bindings: Arc<dyn ConnectionRegistry> = registry.clone();
        let router = router.route(
            "/test-bind/{client}/{replay}",
            get(
                move |axum::extract::Path((id, replay)): axum::extract::Path<(String, bool)>| {
                    let bindings = bindings.clone();
                    async move {
                        let key = bindings.lookup(&id).unwrap().key;
                        let mut initial = Vec::new();
                        if replay {
                            initial.push(record(
                                "sync_session",
                                Some("s1"),
                                "x".repeat(1024 * 1024),
                            ));
                        }
                        initial.push(record("session_init", Some("s1"), "init"));
                        initial.push(record("context_stats", Some("s1"), "context"));
                        bindings
                            .bind_session_with_initial(
                                &key,
                                EventSubscription {
                                    session_id: "s1".into(),
                                    events: Box::pin(futures_util::stream::pending()),
                                },
                                initial,
                            )
                            .map_or_else(
                                |error| {
                                    if error.kind == ErrorKind::Conflict {
                                        StatusCode::BAD_REQUEST
                                    } else {
                                        StatusCode::SERVICE_UNAVAILABLE
                                    }
                                },
                                |_| StatusCode::OK,
                            )
                    }
                },
            ),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let stop = CancellationToken::new();
        let server = tokio::spawn(crate::platform::serve(listener, router, stop.clone()));
        Self {
            address,
            stop,
            server,
            registry,
        }
    }

    async fn connect(&self, query: &str, role: &str) -> std::result::Result<Peer, WsError> {
        let mut request = format!("ws://{}/ws{query}", self.address)
            .into_client_request()
            .unwrap();
        request
            .headers_mut()
            .insert("x-test-role", role.parse().unwrap());
        timeout(WAIT, connect_async(request))
            .await
            .unwrap()
            .map(|(peer, _)| peer)
    }

    async fn peer(&self, query: &str, role: &str) -> (Peer, Value) {
        let mut peer = self.connect(query, role).await.unwrap();
        let hello = value(&mut peer).await;
        assert_eq!(hello["type"], "connected");
        (peer, hello)
    }

    async fn end(self) {
        self.stop.cancel();
        timeout(WAIT, self.server).await.unwrap().unwrap().unwrap();
        timeout(WAIT, self.registry.shutdown())
            .await
            .unwrap()
            .unwrap();
        assert!(TcpListener::bind(self.address).await.is_ok());
    }
}

async fn next(peer: &mut Peer) -> Message {
    timeout(WAIT, peer.next()).await.unwrap().unwrap().unwrap()
}

async fn value(peer: &mut Peer) -> Value {
    loop {
        match next(peer).await {
            Message::Ping(_) => peer.flush().await.unwrap(),
            Message::Text(text) => return serde_json::from_str(&text).unwrap(),
            other => panic!("expected JSON text, received {other:?}"),
        }
    }
}

async fn send(peer: &mut Peer, value: Value) {
    timeout(WAIT, peer.send(Message::text(value.to_string())))
        .await
        .unwrap()
        .unwrap();
}

fn assert_denied(error: WsError) {
    let WsError::Http(response) = error else {
        panic!("expected HTTP rejection: {error}");
    };
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn real_handshake_peer_address_and_missing_ports() {
    let gateway = Harness::start(Limits::default(), None, None).await;
    let query = "?client_id=default&client_id=%E4%B8%AD+1";
    assert_denied(
        gateway
            .connect("?client_id=default", "user")
            .await
            .unwrap_err(),
    );
    assert_denied(
        gateway
            .connect("?client_id=", "tool_runtime")
            .await
            .unwrap_err(),
    );
    assert_denied(gateway.connect(query, "bad").await.unwrap_err());
    let mut request = format!("ws://{}/ws{query}", gateway.address)
        .into_client_request()
        .unwrap();
    request
        .headers_mut()
        .insert("origin", "https://foreign.example".parse().unwrap());
    assert_denied(connect_async(request).await.unwrap_err());
    let (mut peer, hello) = gateway.peer(query, "user").await;
    assert_eq!(hello["client_id"], "中 1");
    assert_denied(gateway.connect(query, "tool_runtime").await.unwrap_err());
    assert_eq!(hello["session_list_watch"], 1);
    let request = fixture()["request"].clone();
    send(&mut peer, request).await;
    let unavailable = value(&mut peer).await;
    assert_eq!(unavailable["status_code"], 503);
    assert_eq!(unavailable["request_id"], "r1");
    assert_eq!(unavailable["session_id"], "s1");
    send(&mut peer, fixture()["tool_result"].clone()).await;
    assert_eq!(value(&mut peer).await["message"], "tool hosts unavailable");

    let mut http = TcpStream::connect(gateway.address).await.unwrap();
    let local = http.local_addr().unwrap();
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    http.write_all(b"GET /peer HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
        .await
        .unwrap();
    let mut response = String::new();
    timeout(WAIT, http.read_to_string(&mut response))
        .await
        .unwrap()
        .unwrap();
    assert!(response.ends_with(&local.to_string()), "{response}");
    gateway.end().await;
    let Message::Close(Some(close)) = next(&mut peer).await else {
        panic!("expected shutdown close");
    };
    assert_eq!(u16::from(close.code), 1001);
}

struct Sessions {
    posted: mpsc::UnboundedSender<InboundMessage>,
    gate: Option<Arc<Notify>>,
}

#[async_trait::async_trait]
impl SessionPort for Sessions {
    async fn post(&self, message: InboundMessage, _cancel: &CancellationToken) -> Result<()> {
        let session = message.context.session_id.clone();
        self.posted.send(message).unwrap();
        if let Some(gate) = &self.gate {
            gate.notified().await;
        }
        if session == "legacy-inactive-ask" {
            let mut error = GatewayError::new(
                ErrorKind::InvalidInput,
                "no active feedback waiter for this tool_call_id",
            );
            error.source = Some(RequestErrorCode("feedback_waiter_inactive").into());
            return Err(error);
        }
        if session == "inactive-ask" {
            return Err(GatewayError::new(
                ErrorKind::InvalidInput,
                "no active feedback waiter for this tool_call_id",
            )
            .with_code("feedback_waiter_inactive"));
        }
        let kind = match session.as_str() {
            "missing" => ErrorKind::NotFound,
            "busy" => ErrorKind::Conflict,
            "invalid" => ErrorKind::InvalidInput,
            "overloaded" => ErrorKind::Overloaded,
            "internal" => ErrorKind::Internal,
            _ => return Ok(()),
        };
        Err(GatewayError::new(kind, "post rejected"))
    }

    async fn interrupt(&self, _: &str, _: &CancellationToken) -> Result<()> {
        unreachable!()
    }
    async fn subscribe(
        &self,
        _: SessionSubscription,
        _: CancellationToken,
    ) -> Result<EventSubscription> {
        unreachable!()
    }
}

#[tokio::test]
async fn real_requests_keep_correlation_and_recover_after_invalid_frames() {
    let (posted, mut posts) = mpsc::unbounded_channel();
    let gateway = Harness::start(
        Limits::default(),
        Some(Arc::new(Sessions { posted, gate: None })),
        None,
    )
    .await;
    let (mut peer, hello) = gateway.peer("?client_id=user-1", "user").await;
    let mut base = fixture()["connected"].clone();
    base["session_list_token"] = hello["session_list_token"].clone();
    assert_eq!(hello, base);
    peer.send(Message::text("not json")).await.unwrap();
    send(&mut peer, json!(["unexpected"])).await;
    let bad = value(&mut peer).await;
    assert_eq!(bad["status_code"], 500);
    assert!(bad.get("session_id").is_none());
    send(
        &mut peer,
        json!({"session_id":"invalid", "content":"x", "request_id":"has spaces"}),
    )
    .await;
    let bad_id = value(&mut peer).await;
    assert_eq!(bad_id["status_code"], 400);
    assert!(bad_id.get("session_id").is_none());
    assert_ne!(bad_id["request_id"], "has spaces");
    peer.send(Message::text(
        r#"{"session_id":"s1","content":"\ud800","request_id":"surrogate"}"#,
    ))
    .await
    .unwrap();
    let invalid_content = value(&mut peer).await;
    assert_eq!(invalid_content["status_code"], 400);
    assert_eq!(invalid_content["request_id"], "surrogate");
    assert_eq!(invalid_content["session_id"], "s1");
    assert!(posts.try_recv().is_err());
    send(&mut peer, json!({"session_id":"inactive-ask","content":"","request_id":"answer","tool_call_id":"ask"})).await;
    let inactive = value(&mut peer).await;
    assert_eq!(inactive["status_code"], 400);
    assert_eq!(inactive["request_id"], "answer");
    assert_eq!(inactive["session_id"], "inactive-ask");
    assert_eq!(inactive["error_code"], "feedback_waiter_inactive");
    assert!(
        timeout(WAIT, posts.recv())
            .await
            .unwrap()
            .unwrap()
            .sender
            .is_none()
    );
    assert_eq!(
        inactive["message"],
        "no active feedback waiter for this tool_call_id"
    );
    send(&mut peer, json!({"session_id":"legacy-inactive-ask","content":"","request_id":"legacy-answer","tool_call_id":"ask"})).await;
    let legacy = value(&mut peer).await;
    assert_eq!(legacy["status_code"], 400);
    assert_eq!(legacy["request_id"], "legacy-answer");
    assert_eq!(legacy["error_code"], "feedback_waiter_inactive");
    assert_eq!(
        timeout(WAIT, posts.recv())
            .await
            .unwrap()
            .unwrap()
            .context
            .request_id,
        "legacy-answer"
    );
    let mut request = fixture()["request"].clone();
    request["sender"] = "wake".into();
    send(&mut peer, request.clone()).await;
    let post = timeout(WAIT, posts.recv()).await.unwrap().unwrap();
    assert_eq!(post.content, request["content"].as_str().unwrap());
    assert_eq!(post.media[0].name.as_deref(), Some("示例.png"));
    assert_eq!(post.origin_session_id.as_deref(), Some("peer"));
    assert_eq!(post.tool_call_id.as_deref(), Some("ask-1"));
    assert_eq!(post.context.client_id.as_deref(), Some("user-1"));
    assert_eq!(post.sender, None);
    for (sid, status) in [
        ("missing", 500),
        ("busy", 409),
        ("invalid", 400),
        ("overloaded", 500),
        ("internal", 500),
    ] {
        send(
            &mut peer,
            json!({"session_id":sid,"content":"x","request_id":sid}),
        )
        .await;
        let rejection = value(&mut peer).await;
        assert_eq!(rejection["status_code"], status);
        assert_eq!(
            rejection["message"],
            if sid == "internal" {
                "Internal Server Error"
            } else {
                "post rejected"
            }
        );
        assert_eq!(rejection["session_id"], sid);
        assert_eq!(rejection["request_id"], sid);
        assert_eq!(
            timeout(WAIT, posts.recv())
                .await
                .unwrap()
                .unwrap()
                .context
                .request_id,
            sid
        );
    }
    request["media"][0]["bytes"] = json!("1_0");
    request["media"][0]["width"] = json!(8.0);
    request["media"][0]["height"] = json!(" 6.0 ");
    send(&mut peer, request).await;
    let media = timeout(WAIT, posts.recv())
        .await
        .unwrap()
        .unwrap()
        .media
        .remove(0);
    assert_eq!((media.bytes, media.width, media.height), (10, 8, 6));
    for invalid in ["1__0", "_1", "1_", "1._0"] {
        let mut request = fixture()["request"].clone();
        request["media"][0]["bytes"] = json!(invalid);
        send(&mut peer, request).await;
        assert_eq!(value(&mut peer).await["status_code"], 500);
        assert!(posts.try_recv().is_err());
    }
    send(
        &mut peer,
        json!({"session_id":"s1","content":"uses generated id"}),
    )
    .await;
    let generated = timeout(WAIT, posts.recv()).await.unwrap().unwrap();
    assert_eq!(generated.context.request_id.len(), 32);
    gateway.end().await;
}

#[tokio::test]
async fn controls_run_while_application_is_waiting_and_input_limit_is_visible() {
    let (posted, mut posts) = mpsc::unbounded_channel();
    let session = Arc::new(Sessions {
        posted,
        gate: Some(Arc::new(Notify::new())),
    });
    let gateway = Harness::start(
        Limits {
            inbound_message: 512,
            ..Limits::default()
        },
        Some(session),
        None,
    )
    .await;
    let (mut peer, _) = gateway.peer("", "user").await;
    send(&mut peer, json!({"session_id":"s1","content":"held"})).await;
    timeout(WAIT, posts.recv()).await.unwrap().unwrap();
    peer.send(Message::Ping(Vec::from(b"probe").into()))
        .await
        .unwrap();
    assert_eq!(
        next(&mut peer).await,
        Message::Pong(Vec::from(b"probe").into())
    );
    peer.send(Message::text("x".repeat(513))).await.unwrap();
    let Message::Close(Some(close)) = next(&mut peer).await else {
        panic!("expected capacity close");
    };
    assert_eq!(u16::from(close.code), 1009);
    gateway.end().await;
}

#[tokio::test]
async fn directed_session_and_list_streams_preserve_identity_and_replacement() {
    let gateway = Harness::start(Limits::default(), None, None).await;
    let (mut a, a_hello) = gateway.peer("?client_id=a", "user").await;
    let (mut b, _) = gateway.peer("?client_id=b", "user").await;
    let (mut tool, hello) = gateway.peer("?client_id=tool-1", "tool_runtime").await;
    assert_eq!(hello, fixture()["tool_connected"]);
    let registry = &gateway.registry;
    let first = registry.lookup("a").unwrap();
    let (old, events) = items();
    registry
        .bind_session(
            &first.key,
            EventSubscription {
                session_id: "s1".into(),
                events,
            },
        )
        .unwrap();
    old.send(Ok(record("sync_session", Some("s1"), "snapshot")))
        .await
        .unwrap();
    old.send(Ok(record("session_init", Some("s1"), "init")))
        .await
        .unwrap();
    old.send(Ok(record("text", Some("s1"), "old live")))
        .await
        .unwrap();
    for kind in ["sync_session", "session_init", "text"] {
        assert_eq!(value(&mut a).await["type"], kind);
    }
    let (new, events) = items();
    registry
        .bind_session(
            &first.key,
            EventSubscription {
                session_id: "s1".into(),
                events,
            },
        )
        .unwrap();
    timeout(WAIT, old.closed()).await.unwrap();
    new.send(Ok(record("text", None, "new live")))
        .await
        .unwrap();
    let live = value(&mut a).await;
    assert_eq!(live["content"], "new live");
    assert_eq!(live["session_id"], "s1");
    registry
        .publish(
            Audience::Client("a".into()),
            record("text", None, "private"),
        )
        .unwrap();
    registry
        .publish(Audience::Global, record("text", None, "public"))
        .unwrap();
    assert_eq!(value(&mut a).await["content"], "private");
    assert_eq!(value(&mut a).await["content"], "public");
    assert_eq!(value(&mut b).await["content"], "public");
    send(
        &mut tool,
        json!({"session_id":"s1","content":"must be rejected"}),
    )
    .await;
    assert_eq!(
        value(&mut tool).await["message"],
        "tool_runtime role cannot send user messages"
    );
    assert!(registry.lookup("tool-1").is_err());

    assert_eq!(
        registry.authorize_list("a", "wrong").err().unwrap().kind,
        ErrorKind::Forbidden
    );
    let token = a_hello["session_list_token"].as_str().unwrap();
    assert_eq!(registry.authorize_list("a", token).unwrap().key, first.key);
    let (list, frames) = items();
    registry.bind_list(&first.key, 2, frames).unwrap();
    assert_eq!(
        registry
            .bind_list(&first.key, 1, items().1)
            .unwrap_err()
            .kind,
        ErrorKind::Conflict
    );
    registry.unbind_list(&first.key, 1);
    list.send(Ok(
        json!({"type":"session_list_changed","generation":2,"seq":1,"upsert":[],"remove":[]})
            .as_object()
            .unwrap()
            .clone(),
    ))
    .await
    .unwrap();
    assert_eq!(value(&mut a).await["seq"], 1);
    list.send(Err(GatewayError::new(ErrorKind::Lagged, "lagged")))
        .await
        .unwrap();
    assert_eq!(value(&mut a).await, fixture()["list_reset"]);
    let (fresh, frames) = items();
    registry.bind_list(&first.key, 3, frames).unwrap();
    registry.unbind_list(&first.key, 2);
    registry.unbind_list(&first.key, 3);
    timeout(WAIT, fresh.closed()).await.unwrap();
    assert_eq!(
        registry
            .bind_list(&first.key, 3, items().1)
            .unwrap_err()
            .kind,
        ErrorKind::Conflict
    );
    registry.unbind_session(&first.key, "s1");
    timeout(WAIT, new.closed()).await.unwrap();

    a.close(None).await.unwrap();
    // Waiting for the close response also lets the server release the old identity.
    assert!(matches!(next(&mut a).await, Message::Close(_)));
    timeout(WAIT, first.closed.cancelled()).await.unwrap();
    let (mut a, new_hello) = gateway.peer("?client_id=a", "user").await;
    let current = registry.lookup("a").unwrap();
    assert_ne!(current.key, first.key);
    assert_ne!(new_hello["session_list_token"], token);
    assert_eq!(
        registry.authorize_list("a", token).err().unwrap().kind,
        ErrorKind::Forbidden
    );
    let (feed, events) = items();
    registry
        .bind_session(
            &current.key,
            EventSubscription {
                session_id: "s1".into(),
                events,
            },
        )
        .unwrap();
    registry.unbind_session(&first.key, "s1");
    assert_eq!(
        registry
            .bind_list(&first.key, 99, items().1)
            .unwrap_err()
            .kind,
        ErrorKind::Conflict
    );
    feed.send(Ok(record("text", None, "current")))
        .await
        .unwrap();
    assert_eq!(value(&mut a).await["content"], "current");
    gateway.end().await;
    assert!(feed.is_closed());
    assert!(current.closed.is_cancelled());
}

#[tokio::test]
async fn tcp_chunking_matches_base_and_finishes_before_the_next_event() {
    let gateway = Harness::start(
        Limits {
            frame_bytes: 320,
            ..Limits::default()
        },
        None,
        None,
    )
    .await;
    let (mut peer, _) = gateway.peer("?client_id=chunk", "user").await;
    let base = fixture();
    let mut event = record(
        "text",
        Some("s1"),
        base["event"]["content"].as_str().unwrap(),
    );
    event
        .fields
        .insert("parent_uuid".into(), "disk-only".into());
    event
        .fields
        .insert("target".into(), json!({"scope":"global"}));
    event.fields.insert("role".into(), "event".into());
    event.fields.insert("omitted".into(), Value::Null);
    gateway.registry.publish(Audience::Global, event).unwrap();
    gateway
        .registry
        .publish(Audience::Global, record("text", Some("s1"), "after"))
        .unwrap();
    let mut assembled = String::new();
    let mut id = None;
    let mut index = 0;
    loop {
        let message = next(&mut peer).await;
        let text = message.to_text().unwrap();
        assert!(text.len() <= 320);
        assert!(text.starts_with(r#"{"type":"_chunk""#));
        let part: Value = serde_json::from_str(text).unwrap();
        assert_eq!(&part["id"], id.get_or_insert_with(|| part["id"].clone()));
        assert_eq!(part["of_type"], "text");
        assert_eq!(part["index"], index);
        assembled.push_str(part["data"].as_str().unwrap());
        index += 1;
        if part["count"] == index {
            break;
        }
    }
    assert!(index > 1);
    let base_payload: String = base["frames"]
        .as_array()
        .unwrap()
        .iter()
        .map(|part| {
            serde_json::from_str::<Value>(part.as_str().unwrap()).unwrap()["data"]
                .as_str()
                .unwrap()
                .to_owned()
        })
        .collect();
    assert_eq!(
        serde_json::from_str::<Value>(&assembled).unwrap(),
        base["event"]
    );
    assert_eq!(
        serde_json::from_str::<Value>(&base_payload).unwrap(),
        base["event"]
    );
    assert_eq!(value(&mut peer).await["content"], "after");
    let mut error = error_frame(
        Some(&RequestContext {
            session_id: "s1".into(),
            request_id: "r1".into(),
            client_id: None,
        }),
        400,
        "bad input".into(),
    );
    if let Payload::Event(event) = &mut error {
        event.created_at = "2026-09-13T05:47:00.000321".parse().unwrap();
    }
    let frames = encode(&error, 320).unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&frames[0]).unwrap(),
        base["error"]
    );
    gateway.end().await;
}

#[tokio::test]
async fn initial_replay_uses_the_default_wire_chunk_limit() {
    let limits = Limits::default();
    let gateway = Harness::start(limits, None, None).await;
    let (mut peer, _) = gateway.peer("?client_id=large-replay", "user").await;
    let key = gateway.registry.lookup("large-replay").unwrap().key;
    let mut content = "x".repeat(limits.frame_bytes + 512 * 1024);
    content.push_str("末尾\n<\"path\\tail\"> ");
    let sync = record("sync_session", Some("s1"), content.clone());
    let (send, events) = items();
    gateway
        .registry
        .bind_session_with_initial(
            &key,
            EventSubscription {
                session_id: "s1".into(),
                events,
            },
            vec![sync, record("session_init", Some("s1"), "next")],
        )
        .unwrap();
    let mut assembled = String::new();
    let mut id = None;
    let mut count = 0;
    loop {
        let frame = next(&mut peer).await;
        let text = frame.to_text().unwrap();
        assert!(text.len() <= limits.frame_bytes);
        let part: Value = serde_json::from_str(text).unwrap();
        assert_eq!(part["type"], "_chunk");
        assert_eq!(part["of_type"], "sync_session");
        assert_eq!(&part["id"], id.get_or_insert_with(|| part["id"].clone()));
        assert_eq!(part["index"], count);
        assembled.push_str(part["data"].as_str().unwrap());
        count += 1;
        if part["count"] == count {
            break;
        }
    }
    assert!(count > 1);
    let event: Value = serde_json::from_str(&assembled).unwrap();
    assert_eq!(event["content"].as_str().unwrap(), content);
    assert_eq!(value(&mut peer).await["type"], "session_init");
    send.send(Ok(record("text", Some("s1"), "continued")))
        .await
        .unwrap();
    assert_eq!(value(&mut peer).await["content"], "continued");
    gateway.end().await;
}

#[tokio::test]
async fn no_recipient_skips_event_admission() {
    let limits = Limits {
        outbound_bytes: 1024,
        ..Limits::default()
    };
    let gateway = Harness::start(limits, None, None).await;
    let (_peer, _) = gateway.peer("?client_id=tool", "tool_runtime").await;
    gateway
        .registry
        .publish(Audience::Global, record("text", None, "x".repeat(2048)))
        .unwrap();
    gateway
        .registry
        .publish(
            Audience::Client("missing".into()),
            record("text", None, "x".repeat(2048)),
        )
        .unwrap();
    assert_eq!(gateway.registry.metrics().pending_bytes, 0);
    gateway.end().await;
}

#[tokio::test]
async fn recycling_initial_replay_still_acknowledges_the_http_exchange() {
    let gateway = Harness::start(
        Limits {
            outbound_bytes: 2048,
            ..Limits::default()
        },
        None,
        None,
    )
    .await;
    let (mut peer, _) = gateway.peer("?client_id=replay", "user").await;
    let (mut healthy, _) = gateway.peer("?client_id=healthy", "user").await;
    let http = reqwest::Client::new();
    let response = http
        .get(format!("http://{}/test-bind/replay/true", gateway.address))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let Message::Close(Some(close)) = next(&mut peer).await else {
        panic!("expected slow-consumer close");
    };
    assert_eq!(u16::from(close.code), 1013);
    assert_eq!(gateway.registry.metrics().backlog_exceeded, 1);
    gateway
        .registry
        .publish(
            Audience::Client("healthy".into()),
            record("text", None, "kept"),
        )
        .unwrap();
    assert_eq!(value(&mut healthy).await["content"], "kept");
    gateway.end().await;
}

#[tokio::test]
async fn real_slow_consumer_is_dropped_independently() {
    let gateway = Harness::start(
        Limits {
            outbound_bytes: 16 * 1024 * 1024,
            ..Limits::default()
        },
        None,
        None,
    )
    .await;
    let (mut slow_peer, _) = gateway.peer("?client_id=slow", "user").await;
    let (mut healthy, _) = gateway.peer("?client_id=healthy", "user").await;
    let slow = gateway.registry.lookup("slow").unwrap();
    let publish = || {
        gateway.registry.publish(
            Audience::Client("slow".into()),
            record("text", None, "a".repeat(12 * 1024 * 1024)),
        )
    };
    publish().unwrap();
    let MaybeTlsStream::Plain(socket) = slow_peer.get_ref() else {
        unreachable!()
    };
    assert_eq!(
        timeout(WAIT, socket.peek(&mut [0])).await.unwrap().unwrap(),
        1
    );
    assert!(gateway.registry.metrics().largest_pending_bytes > 8 * 1024 * 1024);
    assert_eq!(publish().unwrap_err().kind, ErrorKind::Overloaded);
    gateway
        .registry
        .publish(Audience::Global, record("text", None, "healthy"))
        .unwrap();
    assert_eq!(value(&mut healthy).await["content"], "healthy");
    timeout(WAIT, slow.closed.cancelled()).await.unwrap();
    assert_eq!(gateway.registry.metrics().backlog_exceeded, 1);
    let first = value(&mut slow_peer).await;
    assert_eq!(first["type"], "_chunk");
    assert_eq!(first["index"], 0);
    assert_eq!(first["count"], 2);
    let plain = wire::encode_text(&Payload::Event(record(
        "text",
        None,
        "a".repeat(12 * 1024 * 1024),
    )))
    .unwrap();
    let fragment = first["data"].as_str().unwrap();
    assert!(fragment.len() > 7 * 1024 * 1024 && plain.starts_with(fragment));
    assert_backlog_close(&mut slow_peer).await;
    gateway.end().await;
}

#[derive(Default)]
struct Hosts {
    attached: Mutex<HashMap<String, Arc<dyn ToolHostWriter>>>,
    results: Mutex<Vec<(String, RemoteResult)>>,
    detached: Notify,
}

impl ToolHosts for Hosts {
    fn attach(&self, client_id: &str, writer: Arc<dyn ToolHostWriter>) -> Result<()> {
        self.attached
            .lock()
            .unwrap()
            .insert(client_id.into(), writer);
        Ok(())
    }
    fn complete(&self, client_id: &str, result: RemoteResult) -> Result<()> {
        self.results
            .lock()
            .unwrap()
            .push((client_id.into(), result));
        if client_id != "tool-1" {
            return Err(GatewayError::new(
                ErrorKind::Forbidden,
                "tool result belongs to another host",
            ));
        }
        Ok(())
    }
    fn detach(&self, client_id: &str, _: &str) {
        self.attached.lock().unwrap().remove(client_id);
        self.detached.notify_one();
    }
}

fn remote(
    call_id: &str,
    deadline: Instant,
    cancel: CancellationToken,
    arguments: Value,
) -> RemoteWrite {
    RemoteWrite {
        call: RemoteCall {
            call_id: call_id.into(),
            name: "Echo".into(),
            arguments: arguments.as_object().unwrap().clone().into(),
        },
        deadline,
        cancel,
    }
}

#[tokio::test]
async fn remote_io_uses_real_receipts_and_the_bound_host_identity() {
    let hosts = Arc::new(Hosts::default());
    let gateway = Harness::start(
        Limits {
            frame_bytes: 320,
            ..Limits::default()
        },
        None,
        Some(hosts.clone()),
    )
    .await;
    let (mut host, _) = gateway.peer("?client_id=tool-1", "tool_runtime").await;
    let (mut other, _) = gateway.peer("?client_id=tool-2", "tool_runtime").await;
    let writer = hosts.attached.lock().unwrap()["tool-1"].clone();
    let receipt = writer
        .try_send(remote(
            "call-1",
            Instant::now() + WAIT,
            CancellationToken::new(),
            json!({"text":"中","optional":null}),
        ))
        .unwrap();
    assert_eq!(value(&mut host).await, fixture()["tool_request"]);
    timeout(WAIT, receipt).await.unwrap().unwrap().unwrap();
    send(&mut other, fixture()["tool_result"].clone()).await;
    send(&mut other, json!({"content":"not allowed"})).await;
    assert_eq!(
        value(&mut other).await["message"],
        "tool_runtime role cannot send user messages"
    );
    send(&mut host, fixture()["tool_result"].clone()).await;
    send(&mut host, json!({"call_id":"compact"})).await;
    send(&mut host, json!({"call_id":"bad-type","type":"invalid"})).await;
    assert_eq!(value(&mut host).await["status_code"], 500);
    send(&mut host, json!({"content":"not allowed"})).await;
    assert_eq!(
        value(&mut host).await["message"],
        "tool_runtime role cannot send user messages"
    );
    {
        let results = hosts.results.lock().unwrap();
        assert_eq!(results.len(), 3);
        assert_eq!(results[0].0, "tool-2");
        assert_eq!(results[1].0, "tool-1");
        assert_eq!(results[1].1.call_id, "call-1");
        assert_eq!(results[1].1.result, "工具结果");
        assert!(results[1].1.is_error);
        let base = fixture();
        assert_eq!(results[2].0, "tool-1");
        assert_eq!(results[2].1.call_id, base["compact_tool_result"]["call_id"]);
        assert_eq!(results[2].1.result, base["compact_tool_result"]["result"]);
        assert!(!results[2].1.is_error);
    }
    gateway.end().await;
    assert!(hosts.attached.lock().unwrap().is_empty());
    assert_eq!(
        writer
            .try_send(remote(
                "late",
                Instant::now() + WAIT,
                CancellationToken::new(),
                json!({})
            ))
            .unwrap_err()
            .kind,
        ErrorKind::Unavailable
    );
}

#[tokio::test]
async fn remote_socket_encodes_exact_arguments_and_reports_depth_failure_without_writing() {
    use crate::boundary::json::{history_key, literal_value};

    let hosts = Arc::new(Hosts::default());
    let gateway = Harness::start(Limits::default(), None, Some(hosts.clone())).await;
    let (mut peer, _) = gateway.peer("?client_id=precise", "tool_runtime").await;
    let writer = hosts.attached.lock().unwrap()["precise"].clone();
    let positive = "18446744073709551617";
    let negative = "-18446744073709551617";
    let scalar = literal_value(positive);
    let key = scalar.as_object().unwrap().keys().next().unwrap();
    let key_on_wire = serde_json::to_string(key).unwrap();
    let actual_object = Value::Object(Document::from_iter([(
        history_key(key.clone()),
        "41".into(),
    )]));
    let mut mixed = literal_value(negative);
    for _ in 0..70 {
        mixed = Value::Array(vec![Value::Object(Document::from_iter([(
            "k".into(),
            mixed,
        )]))]);
    }
    let mut precise = remote(
        "exact",
        Instant::now() + WAIT,
        CancellationToken::new(),
        json!({}),
    );
    precise.call.arguments.extend([
        ("integer".into(), scalar.clone()),
        ("text".into(), positive.into()),
        ("actual".into(), actual_object),
        ("tree".into(), mixed),
        ("nonfinite".into(), literal_value("NaN")),
    ]);
    let receipt = writer.try_send(precise).unwrap();
    let frame = next(&mut peer).await;
    let expected = format!(
        r#"{{"type":"tool_call_request","call_id":"exact","name":"Echo","arguments":{{"integer":{positive},"text":"{positive}","actual":{{{key_on_wire}:"41"}},"tree":{}{negative}{},"nonfinite":null}}}}"#,
        "[{\"k\":".repeat(70),
        "}]".repeat(70),
    );
    assert_eq!(frame.to_text().unwrap(), expected);
    timeout(WAIT, receipt).await.unwrap().unwrap().unwrap();

    let mut too_deep = scalar;
    for _ in 0..255 {
        too_deep = Value::Array(vec![too_deep]);
    }
    let mut invalid = remote(
        "invalid",
        Instant::now() + WAIT,
        CancellationToken::new(),
        json!({}),
    );
    invalid.call.arguments.insert("tree".into(), too_deep);
    let receipt = writer.try_send(invalid).unwrap();
    let error = timeout(WAIT, receipt).await.unwrap().unwrap().unwrap_err();
    assert_eq!(error.kind, ErrorKind::Unavailable);
    assert!(error.detail.contains("serialization depth"));
    let receipt = writer
        .try_send(remote(
            "next",
            Instant::now() + WAIT,
            CancellationToken::new(),
            json!({}),
        ))
        .unwrap();
    assert_eq!(value(&mut peer).await["call_id"], "next");
    timeout(WAIT, receipt).await.unwrap().unwrap().unwrap();
    gateway.end().await;
}

#[tokio::test]
async fn queued_remote_expiry_and_cancellation_do_not_reach_the_socket() {
    let hosts = Arc::new(Hosts::default());
    let gateway = Harness::start(Limits::default(), None, Some(hosts.clone())).await;
    let (mut peer, _) = gateway.peer("?client_id=declared", "user").await;
    let writer = hosts.attached.lock().unwrap()["declared"].clone();
    gateway
        .registry
        .publish(
            Audience::Global,
            record("text", None, "a".repeat(12 * 1024 * 1024)),
        )
        .unwrap();
    let cancel = CancellationToken::new();
    let cancelled = writer
        .try_send(remote(
            "cancelled",
            Instant::now() + WAIT,
            cancel.clone(),
            json!({}),
        ))
        .unwrap();
    let expiry = Instant::now() + Duration::from_millis(50);
    let expired = writer
        .try_send(remote(
            "expired",
            expiry,
            CancellationToken::new(),
            json!({}),
        ))
        .unwrap();
    cancel.cancel();
    tokio::time::sleep_until(expiry).await;
    let alive = writer
        .try_send(remote(
            "active",
            Instant::now() + WAIT,
            CancellationToken::new(),
            json!({"text":"a".repeat(512)}),
        ))
        .unwrap();
    loop {
        let frame = value(&mut peer).await;
        if frame["type"] != "_chunk" {
            assert_eq!(frame["call_id"], "active");
            break;
        }
    }
    assert_eq!(
        cancelled.await.unwrap().unwrap_err().kind,
        ErrorKind::Cancelled
    );
    assert_eq!(
        expired.await.unwrap().unwrap_err().kind,
        ErrorKind::TimedOut
    );
    alive.await.unwrap().unwrap();
    gateway.end().await;
}

#[tokio::test]
async fn stalled_remote_socket_write_times_out_and_releases_its_host() {
    let hosts = Arc::new(Hosts::default());
    let gateway = Harness::start(Limits::default(), None, Some(hosts.clone())).await;
    let (_peer, _) = gateway.peer("?client_id=tool-1", "tool_runtime").await;
    let writer = hosts.attached.lock().unwrap()["tool-1"].clone();
    let receipt = writer
        .try_send(remote(
            "stalled",
            Instant::now() + Duration::from_secs(1),
            CancellationToken::new(),
            json!({"text":"x".repeat(15 * 1024 * 1024)}),
        ))
        .unwrap();
    assert_eq!(
        timeout(WAIT, receipt)
            .await
            .unwrap()
            .unwrap()
            .unwrap_err()
            .kind,
        ErrorKind::TimedOut
    );
    timeout(WAIT, hosts.detached.notified()).await.unwrap();
    assert_eq!(gateway.registry.metrics().write_timeout, 1);
    assert!(hosts.attached.lock().unwrap().is_empty());
    gateway.end().await;
}

#[tokio::test]
async fn base_origin_policy_rejects_foreign_and_accepts_loopback_over_tcp() {
    use crate::platform::{AccessMode, AuthPolicy, RequestPolicy, app_router, serve};

    let auth = Arc::new(AuthPolicy::default());
    let policy = RequestPolicy::new(
        "127.0.0.1".into(),
        Vec::new(),
        Arc::new(move || Ok(AccessMode::Operational(auth.clone()))),
    );
    let (ws, registry) = new(Dependencies {
        authenticate: policy.ws_authorizer(),
        sessions: None,
        tool_hosts: None,
    });
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let stop = CancellationToken::new();
    let router = app_router(policy, stop.clone(), vec![ws]);
    let server = tokio::spawn(serve(listener, router, stop.clone()));
    let request = |origin: &'static str| {
        let mut request = format!("ws://{address}/ws").into_client_request().unwrap();
        request
            .headers_mut()
            .insert("origin", origin.parse().unwrap());
        timeout(WAIT, connect_async(request))
    };
    assert_denied(
        request("https://foreign.example")
            .await
            .unwrap()
            .unwrap_err(),
    );
    let (mut peer, _) = request("http://127.0.0.1:5199").await.unwrap().unwrap();
    let hello = value(&mut peer).await;
    assert_eq!(hello["type"], "connected");
    assert!(!hello["client_id"].as_str().unwrap().is_empty());
    stop.cancel();
    timeout(WAIT, server).await.unwrap().unwrap().unwrap();
    registry.shutdown().await.unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn run_gateway_shares_http_and_websocket_policy_and_cleanup() {
    use crate::boundary::config::Paths;
    use crate::platform::{
        AccessMode, AuthPolicy, BindAddress, DEFAULT_HOST, InstanceLock, PlatformBoot,
        PlatformRoutes, WebSocketServices, run_gateway,
    };
    use tokio::sync::oneshot;

    let sandbox = tempfile::tempdir().unwrap();
    let paths = Paths {
        core: sandbox.path().join("core"),
        sessions: sandbox.path().join("sessions"),
    };
    let effective = json!({"gateway": {"auth": {"enabled": true, "keys": [
        {"key":"combined-admin"}, {"key":"combined-tool", "role":"tool_runtime"}
    ]}}});
    let auth = Arc::new(AuthPolicy::from_effective(effective.as_object().unwrap()).unwrap());
    let boot = PlatformBoot {
        paths: paths.clone(),
        endpoint: None,
        origins: vec!["https://allowed.example".into()],
        access: Arc::new(move || Ok(AccessMode::Operational(auth.clone()))),
    };
    let (posted, mut messages) = mpsc::unbounded_channel();
    let hosts = Arc::new(Hosts::default());
    let services = WebSocketServices {
        sessions: Some(Arc::new(Sessions { posted, gate: None })),
        tool_hosts: Some(hosts.clone()),
    };
    let (bound, listening) = oneshot::channel();
    let server = tokio::spawn(run_gateway(
        BindAddress {
            host: None,
            port: Some(0),
        },
        boot,
        |context| async move {
            let mut routes = PlatformRoutes::default();
            let registry = routes.mount_websocket(&context, services);
            bound
                .send((context.listen_addr, registry))
                .map_err(|_| GatewayError::new(ErrorKind::Cancelled, "test receiver closed"))?;
            Ok(routes)
        },
    ));
    let (address, registry) = timeout(WAIT, listening).await.unwrap().unwrap();
    let connect = |query: &str, origin: &'static str, key: Option<&'static str>| {
        let mut request = format!("ws://{address}/ws?{query}")
            .into_client_request()
            .unwrap();
        request
            .headers_mut()
            .insert("origin", origin.parse().unwrap());
        request
            .headers_mut()
            .insert("x-forwarded-host", "foreign.example".parse().unwrap());
        if let Some(key) = key {
            request
                .headers_mut()
                .insert("x-api-key", key.parse().unwrap());
        }
        async move {
            timeout(WAIT, connect_async(request))
                .await
                .unwrap()
                .map(|(peer, _)| peer)
        }
    };
    let loopback = "http://127.0.0.1:5199";
    let shared_id = "client_id=healthy&api_key=combined-admin";
    assert_denied(
        connect(shared_id, "https://foreign.example", None)
            .await
            .unwrap_err(),
    );
    assert_denied(
        connect(shared_id, loopback, Some("wrong-key"))
            .await
            .unwrap_err(),
    );
    assert_denied(
        connect("client_id=healthy", loopback, None)
            .await
            .unwrap_err(),
    );
    let mut healthy = connect(shared_id, loopback, None).await.unwrap();
    let hello = value(&mut healthy).await;
    assert_eq!(hello["type"], "connected");
    assert_eq!(hello["client_id"], "healthy");
    assert_eq!(hello["session_list_watch"], 1);
    let live = registry.lookup("healthy").unwrap();
    send(
        &mut healthy,
        json!({"session_id":"sample","request_id":"combined","content":"test"}),
    )
    .await;
    let message = timeout(WAIT, messages.recv()).await.unwrap().unwrap();
    assert_eq!(message.context.client_id.as_deref(), Some("healthy"));
    assert_eq!(message.context.request_id, "combined");

    assert_denied(
        connect("api_key=combined-tool", loopback, None)
            .await
            .unwrap_err(),
    );
    let mut tool = connect("client_id=tool-peer", loopback, Some("combined-tool"))
        .await
        .unwrap();
    let hello = value(&mut tool).await;
    assert_eq!(hello["type"], "connected");
    assert!(hello.get("session_list_token").is_none());
    assert!(hosts.attached.lock().unwrap().contains_key("tool-peer"));
    assert!(registry.lookup("tool-peer").is_err());
    send(&mut tool, json!({"session_id":"sample","content":"denied"})).await;
    assert_eq!(
        value(&mut tool).await["message"],
        "tool_runtime role cannot send user messages"
    );
    assert!(messages.try_recv().is_err());

    let mut slow = connect(
        "client_id=slow",
        "https://allowed.example",
        Some("combined-admin"),
    )
    .await
    .unwrap();
    assert_eq!(value(&mut slow).await["client_id"], "slow");
    registry
        .publish(
            Audience::Client("slow".into()),
            record("text", None, "a".repeat(12 * 1024 * 1024)),
        )
        .unwrap();
    let MaybeTlsStream::Plain(socket) = slow.get_ref() else {
        unreachable!()
    };
    assert_eq!(
        timeout(WAIT, socket.peek(&mut [0])).await.unwrap().unwrap(),
        1
    );
    for index in 0..1025 {
        registry
            .publish(
                Audience::Client("slow".into()),
                record("text", None, index.to_string()),
            )
            .unwrap();
    }
    assert_eq!(registry.metrics().backlog_exceeded, 0);
    registry
        .publish(
            Audience::Client("healthy".into()),
            record("text", None, "healthy"),
        )
        .unwrap();
    assert_eq!(value(&mut healthy).await["content"], "healthy");
    let slow_connection = registry.lookup("slow").unwrap();
    let first_part = value(&mut slow).await;
    assert_eq!(first_part["type"], "_chunk");
    for _ in 1..first_part["count"].as_u64().unwrap() {
        assert_eq!(value(&mut slow).await["type"], "_chunk");
    }
    for index in 0..1025 {
        assert_eq!(value(&mut slow).await["content"], index.to_string());
    }
    drop(slow);
    timeout(WAIT, slow_connection.closed.cancelled())
        .await
        .unwrap();

    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(WAIT)
        .build()
        .unwrap();
    let health = client
        .get(format!("http://{address}/api/health"))
        .send()
        .await
        .unwrap();
    assert_eq!(health.status(), StatusCode::OK);
    assert_eq!(
        health.json::<Value>().await.unwrap()["service"],
        "wing-gateway"
    );
    let shutdown = || client.post(format!("http://{address}/api/shutdown"));
    assert_eq!(
        shutdown().send().await.unwrap().status(),
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        shutdown()
            .bearer_auth("combined-tool")
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::FORBIDDEN
    );
    let stopped = shutdown()
        .bearer_auth("combined-admin")
        .send()
        .await
        .unwrap();
    assert_eq!(stopped.status(), StatusCode::OK);
    assert_eq!(
        stopped.json::<Value>().await.unwrap()["status"],
        "shutting_down"
    );
    for peer in [&mut healthy, &mut tool] {
        let Message::Close(Some(close)) = next(peer).await else {
            panic!("expected shutdown close");
        };
        assert_eq!(u16::from(close.code), 1001);
    }
    timeout(WAIT, server).await.unwrap().unwrap().unwrap();
    assert!(live.closed.is_cancelled());
    assert!(hosts.attached.lock().unwrap().is_empty());
    assert!(matches!(
        registry.reserve(None, false),
        Err(StatusCode::SERVICE_UNAVAILABLE)
    ));
    assert!(TcpListener::bind(address).await.is_ok());
    assert!(InstanceLock::acquire(&paths, DEFAULT_HOST, 0).is_ok());
}

#[tokio::test]
async fn subscriptions_cross_the_old_limit_and_fence_replacement_generations() {
    let gateway = Harness::start(Limits::default(), None, None).await;
    let (mut peer, hello) = gateway.peer("", "user").await;
    let table = &gateway.registry;
    let key = table
        .lookup(hello["client_id"].as_str().unwrap())
        .unwrap()
        .key;
    let (old, events) = items();
    table
        .bind_session(
            &key,
            EventSubscription {
                session_id: "s1".into(),
                events,
            },
        )
        .unwrap();
    let mut held = Vec::new();
    for index in 0..257 {
        let (send, events) = items();
        table
            .bind_session(
                &key,
                EventSubscription {
                    session_id: format!("pending-{index}"),
                    events,
                },
            )
            .unwrap();
        held.push(send);
    }
    held.last()
        .unwrap()
        .send(Ok(record("text", None, "last")))
        .await
        .unwrap();
    let observed = value(&mut peer).await;
    assert_eq!(observed["session_id"], "pending-256");
    assert_eq!(observed["content"], "last");
    assert!(held.iter().all(|sender| !sender.is_closed()));
    let (replacement, events) = items();
    table
        .bind_session(
            &key,
            EventSubscription {
                session_id: "s1".into(),
                events,
            },
        )
        .unwrap();
    timeout(WAIT, old.closed()).await.unwrap();
    table.unbind_session(&key, "s1");
    timeout(WAIT, replacement.closed()).await.unwrap();

    let (list, frames) = items();
    table.bind_list(&key, 1, frames).unwrap();
    let shared: &dyn ConnectionRegistry = table.as_ref();
    shared.unbind_list_through(&key, 3).unwrap();
    timeout(WAIT, list.closed()).await.unwrap();
    assert_eq!(
        table.bind_list(&key, 2, items().1).unwrap_err().kind,
        ErrorKind::Conflict
    );
    let (list, frames) = items();
    table.bind_list(&key, 4, frames).unwrap();
    table.unbind_list_through(&key, 2).unwrap();
    assert!(!list.is_closed());
    let (current, frames) = items();
    table.bind_list(&key, 5, frames).unwrap();
    timeout(WAIT, list.closed()).await.unwrap();
    table.unbind_list(&key, 4);
    assert!(!current.is_closed());
    gateway.end().await;
}

#[tokio::test]
async fn http_subscribe_acknowledges_initial_frames_while_socket_is_blocked() {
    let gateway = Harness::start(Limits::default(), None, None).await;
    let (mut peer, _) = gateway.peer("?client_id=snapshot", "user").await;
    gateway
        .registry
        .publish(
            Audience::Global,
            record("text", None, "x".repeat(12 * 1024 * 1024)),
        )
        .unwrap();
    let MaybeTlsStream::Plain(socket) = peer.get_ref() else {
        unreachable!()
    };
    assert_eq!(
        timeout(WAIT, socket.peek(&mut [0])).await.unwrap().unwrap(),
        1
    );
    let old_backlog = gateway.registry.metrics().largest_pending_bytes;
    let http = reqwest::Client::builder()
        .no_proxy()
        .timeout(WAIT)
        .build()
        .unwrap();
    let target = format!("http://{}/test-bind/snapshot", gateway.address);
    let status = http
        .get(format!("{target}/true"))
        .send()
        .await
        .unwrap()
        .status();
    assert_eq!(status, StatusCode::OK);
    assert!(gateway.registry.metrics().largest_pending_bytes >= old_backlog + 1024 * 1024);
    assert_eq!(
        http.get(format!("{target}/false"))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );
    loop {
        let frame = value(&mut peer).await;
        if frame["type"] != "_chunk" {
            assert_eq!(frame["type"], "sync_session");
            break;
        }
    }
    for kind in [
        "session_init",
        "context_stats",
        "session_init",
        "context_stats",
    ] {
        assert_eq!(value(&mut peer).await["type"], kind);
    }
    gateway.end().await;
}

#[tokio::test]
async fn a_ping_during_a_cancelled_tcp_tool_write_cannot_deliver_the_call() {
    let hosts = Arc::new(Hosts::default());
    let gateway = Harness::start(Limits::default(), None, Some(hosts.clone())).await;
    let (mut peer, _) = gateway.peer("?client_id=tool-1", "tool_runtime").await;
    let (mut healthy, _) = gateway.peer("", "user").await;
    let writer = hosts.attached.lock().unwrap()["tool-1"].clone();
    let cancel = CancellationToken::new();
    let receipt = writer
        .try_send(remote(
            "partial",
            Instant::now() + WAIT,
            cancel.clone(),
            json!({"text": "x".repeat(15 * 1024 * 1024)}),
        ))
        .unwrap();
    let MaybeTlsStream::Plain(socket) = peer.get_ref() else {
        unreachable!()
    };
    assert_eq!(
        timeout(WAIT, socket.peek(&mut [0])).await.unwrap().unwrap(),
        1
    );
    peer.send(Message::Ping(vec![1].into())).await.unwrap();
    cancel.cancel();
    assert_eq!(
        timeout(WAIT, receipt)
            .await
            .unwrap()
            .unwrap()
            .unwrap_err()
            .kind,
        ErrorKind::Cancelled
    );
    assert!(matches!(
        timeout(WAIT, peer.next()).await.unwrap(),
        Some(Err(_)) | None
    ));
    timeout(WAIT, hosts.detached.notified()).await.unwrap();
    gateway
        .registry
        .publish(Audience::Global, record("text", None, "unaffected"))
        .unwrap();
    assert_eq!(value(&mut healthy).await["content"], "unaffected");
    gateway.end().await;
}

#[tokio::test]
async fn invalid_initial_events_fail_and_initial_backlog_recycles_the_accepted_peer() {
    let registry = Arc::new(Registry::new(Limits {
        outbound_bytes: 2048,
        ..Limits::default()
    }));
    let (lease, mut channels) = registry.reserve(Some("client".into()), false).unwrap();
    lease.client.activate();
    let port: &dyn ConnectionRegistry = registry.as_ref();
    let key = port.lookup("client").unwrap().key;
    assert_eq!(
        port.authorize_list("unknown", "x").err().unwrap().kind,
        ErrorKind::InvalidInput
    );
    let (tool, _tool_channels) = registry.reserve(Some("tool".into()), true).unwrap();
    tool.client.activate();
    assert_eq!(
        port.authorize_list("tool", "x").err().unwrap().kind,
        ErrorKind::InvalidInput
    );
    let subscription = || EventSubscription {
        session_id: "session".into(),
        events: items().1,
    };
    assert_eq!(
        port.bind_session_with_initial(
            &key,
            subscription(),
            vec![record("session_init", Some("other"), "test")]
        )
        .unwrap_err()
        .kind,
        ErrorKind::InvalidInput
    );
    assert!(channels.writes.try_recv().is_err());
    assert!(channels.streams.try_recv().is_err());
    assert_eq!(
        port.publish(Audience::Session, record("session_init", None, "misrouted"))
            .unwrap_err()
            .kind,
        ErrorKind::InvalidInput
    );
    let initial = vec![
        record("session_init", None, "test"),
        record("context_stats", None, "test"),
        record("sync_session", None, "x".repeat(2048)),
    ];
    assert!(matches!(
        registry
            .clone()
            .prepare_session_binding(key.clone(), "session".into(), initial)
            .unwrap()(
            Box::pin(subscription().events.map(|item| item.map(Into::into))),
            Box::new(|| (None, None))
        ),
        Ok(crate::boundary::event::SessionBinding::Recycled)
    ));
    assert!(channels.writes.try_recv().is_err());
    assert!(channels.streams.try_recv().is_err());
    assert!(port.lookup("client").is_err());
    assert_eq!(
        port.unbind_list_through(&key, 4).unwrap_err().kind,
        ErrorKind::InvalidInput
    );
    assert_eq!(registry.metrics().backlog_exceeded, 1);
    drop((lease, tool));
    let (lease, _channels) = registry.reserve(Some("client".into()), false).unwrap();
    lease.client.activate();
    assert_eq!(
        port.publish(
            Audience::Client("client".into()),
            record("text", None, "x".repeat(4096))
        )
        .unwrap_err()
        .kind,
        ErrorKind::Overloaded
    );
    assert!(port.lookup("client").is_err());
    assert_eq!(registry.metrics().backlog_exceeded, 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn past_the_old_global_budget_slow_sockets_preserve_live_and_tool_progress() {
    let hosts = Arc::new(Hosts::default());
    let gateway = Harness::start(Limits::default(), None, Some(hosts.clone())).await;
    let mut stopped = Vec::new();
    for index in 0..9 {
        let id = format!("stopped-{index}");
        let (peer, _) = gateway.peer(&format!("?client_id={id}"), "user").await;
        let mib = 60;
        gateway
            .registry
            .publish(
                Audience::Client(id.clone()),
                record("sync_session", Some("old"), "x".repeat(mib * 1024 * 1024)),
            )
            .unwrap();
        let MaybeTlsStream::Plain(socket) = peer.get_ref() else {
            unreachable!()
        };
        assert_eq!(
            timeout(WAIT, socket.peek(&mut [0])).await.unwrap().unwrap(),
            1
        );
        stopped.push((id, peer));
    }
    let pressure = gateway.registry.metrics().pending_bytes;
    assert!(pressure > 512 * 1024 * 1024, "{pressure}");
    let (mut healthy, _) = gateway.peer("?client_id=healthy", "user").await;
    let (mut host, _) = gateway.peer("?client_id=tool-1", "tool_runtime").await;
    let (mut empty, _) = gateway.peer("?client_id=empty", "user").await;
    let (feed, events) = items();
    let connection = gateway.registry.lookup("empty").unwrap();
    gateway
        .registry
        .bind_session_with_initial(
            &connection.key,
            EventSubscription {
                session_id: "old".into(),
                events,
            },
            vec![record(
                "sync_session",
                Some("old"),
                "x".repeat(2 * 1024 * 1024),
            )],
        )
        .unwrap();
    let initial = value(&mut empty).await;
    assert_eq!(initial["type"], "sync_session");
    assert_eq!(initial["content"].as_str().unwrap().len(), 2 * 1024 * 1024);
    assert!(!feed.is_closed());
    assert!(!connection.closed.is_cancelled());
    let escaped = "\u{1}".repeat(512 * 1024);
    gateway
        .registry
        .publish(
            Audience::Client("empty".into()),
            record("text", Some("old"), escaped.clone()),
        )
        .unwrap();
    assert_eq!(value(&mut empty).await["content"], escaped);
    let start = Instant::now();
    for (kind, text) in [("text", "one"), ("text", "two"), ("turn_result", "settled")] {
        gateway
            .registry
            .publish(
                Audience::Client("healthy".into()),
                record(kind, Some("live"), text),
            )
            .unwrap();
        let received = value(&mut healthy).await;
        assert_eq!(received["type"], kind);
        assert_eq!(received["content"], text);
    }
    let control_ms = start.elapsed().as_secs_f64() * 1000.0;
    let writer = hosts.attached.lock().unwrap()["tool-1"].clone();
    let receipt = writer
        .try_send(remote(
            "call-1",
            Instant::now() + WAIT,
            CancellationToken::new(),
            json!({"text": "中"}),
        ))
        .unwrap();
    assert_eq!(value(&mut host).await["call_id"], "call-1");
    timeout(WAIT, receipt).await.unwrap().unwrap().unwrap();
    send(&mut host, fixture()["tool_result"].clone()).await;
    send(
        &mut host,
        json!({"session_id":"probe","content":"forbidden"}),
    )
    .await;
    assert_eq!(value(&mut host).await["type"], "error");
    assert_eq!(hosts.results.lock().unwrap()[0].1.call_id, "call-1");
    assert!(!connection.closed.is_cancelled());
    empty.send(Message::Ping(vec![4].into())).await.unwrap();
    assert_eq!(next(&mut empty).await, Message::Pong(vec![4].into()));
    assert_eq!(gateway.registry.metrics().backlog_exceeded, 0);
    assert!(gateway.registry.metrics().pending_bytes >= pressure);
    for (id, _) in &stopped {
        assert!(gateway.registry.lookup(id).is_ok());
    }
    let stopped_count = stopped.len();
    drop(stopped);
    let registry = gateway.registry.clone();
    gateway.end().await;
    assert_eq!(registry.metrics().pending_bytes, 0);
    assert_eq!(
        registry
            .input_bytes
            .load(std::sync::atomic::Ordering::Relaxed),
        0
    );
    println!(
        "stopped_tcp={} bulk_bytes={} healthy_three_frames_ms={control_ms:.3} end_to_tool_reply_ms={:.3} recycled=0 after_stop_out=0",
        stopped_count,
        pressure,
        start.elapsed().as_secs_f64() * 1000.0
    );
}

#[tokio::test]
async fn fences_wait_for_socket_write_and_shutdown_sends_admitted_terminal() {
    let gateway = Harness::start(Limits::default(), None, None).await;
    let (mut peer, _) = gateway.peer("?client_id=target", "user").await;
    let (mut other, _) = gateway.peer("?client_id=observer", "user").await;
    let key = gateway.registry.lookup("target").unwrap().key;
    let mut done = record("aside_done", Some("s1"), "answer");
    let mut fence = gateway
        .registry
        .fence_delivery(&mut done, &[key], Instant::now() + WAIT)
        .unwrap();
    assert!(futures_util::poll!(&mut fence).is_pending());
    gateway
        .registry
        .publish(Audience::Client("target".into()), done)
        .unwrap();
    let terminal = value(&mut peer).await;
    assert_eq!(terminal["type"], "aside_done");
    assert!(
        !terminal
            .as_object()
            .unwrap()
            .contains_key("_wing_delivery_fence")
    );
    timeout(WAIT, fence).await.unwrap().unwrap();

    let key = gateway.registry.lookup("target").unwrap().key;
    let mut final_turn = record("turn_result", Some("s1"), "last");
    let fence = gateway
        .registry
        .fence_delivery(&mut final_turn, &[key], Instant::now() + WAIT)
        .unwrap();
    gateway
        .registry
        .publish(Audience::Client("target".into()), final_turn)
        .unwrap();
    gateway.stop.cancel();
    assert_eq!(value(&mut peer).await["type"], "turn_result");
    timeout(WAIT, fence).await.unwrap().unwrap();
    for peer in [&mut peer, &mut other] {
        let Message::Close(Some(close)) = next(peer).await else {
            panic!("expected shutdown close");
        };
        assert_eq!(u16::from(close.code), 1001);
        assert_eq!(close.reason, "gateway shutting down");
    }
    gateway.end().await;
}

#[tokio::test]
async fn delivery_fences_are_scoped_cancellable_and_cross_the_old_limit() {
    let gateway = Harness::start(Limits::default(), None, None).await;
    let (mut target, _) = gateway.peer("?client_id=target", "user").await;
    let key = gateway.registry.lookup("target").unwrap().key;
    let mut event = record("aside_done", Some("s1"), "same key");
    let duplicate = gateway.registry.fence_delivery(
        &mut event,
        &[key.clone(), key.clone()],
        Instant::now() + WAIT,
    );
    assert!(matches!(duplicate, Err(error) if error.kind == ErrorKind::InvalidInput));
    let mut stale = key.clone();
    stale.instance = uuid::Uuid::new_v4();
    let stale = gateway
        .registry
        .fence_delivery(&mut event, &[stale], Instant::now() + WAIT);
    assert!(matches!(stale, Err(error) if error.kind == ErrorKind::Unavailable));
    let now = Instant::now();
    gateway
        .registry
        .fence_delivery(&mut event, &[], now)
        .unwrap()
        .await
        .unwrap();
    let timeout = gateway
        .registry
        .fence_delivery(&mut event, std::slice::from_ref(&key), now)
        .unwrap()
        .await;
    assert_eq!(timeout.unwrap_err().kind, ErrorKind::TimedOut);

    let mut held = Vec::new();
    for _ in 0..257 {
        held.push(
            gateway
                .registry
                .fence_delivery(
                    &mut event,
                    std::slice::from_ref(&key),
                    Instant::now() + WAIT,
                )
                .unwrap(),
        );
    }
    held.pop();
    let final_fence = gateway
        .registry
        .fence_delivery(
            &mut event,
            std::slice::from_ref(&key),
            Instant::now() + WAIT,
        )
        .unwrap();
    gateway
        .registry
        .publish(Audience::Client("target".into()), event.clone())
        .unwrap();
    assert_eq!(value(&mut target).await["content"], "same key");
    final_fence.await.unwrap();
    let pending = gateway
        .registry
        .fence_delivery(&mut event, &[key], Instant::now() + WAIT)
        .unwrap();
    gateway.end().await;
    assert_eq!(pending.await.unwrap_err().kind, ErrorKind::Unavailable);
    drop(held);
}

#[tokio::test]
async fn large_session_and_list_frames_keep_their_subscriptions() {
    let gateway = Harness::start(Limits::default(), None, None).await;
    let (mut peer, _) = gateway.peer("?client_id=client", "user").await;
    let connection = gateway.registry.lookup("client").unwrap();
    let (send_a, a) = items();
    let (send_b, b) = items();
    for (id, events) in [("one", a), ("two", b)] {
        gateway
            .registry
            .bind_session(
                &connection.key,
                EventSubscription {
                    session_id: id.into(),
                    events,
                },
            )
            .unwrap();
    }
    let large = "x".repeat(3 * 1024 * 1024);
    send_a
        .send(Ok(record("text", Some("one"), large.clone())))
        .await
        .unwrap();
    assert_eq!(value(&mut peer).await["content"], large);
    assert!(!send_a.is_closed());
    send_b.send(Ok(record("text", None, "kept"))).await.unwrap();
    assert_eq!(value(&mut peer).await["content"], "kept");
    let (list, frames) = items();
    gateway
        .registry
        .bind_list(&connection.key, 1, frames)
        .unwrap();
    let delta = json!({"type":"session_list_changed","generation":1,"seq":1,"upsert":[large]});
    list.send(Ok(delta.as_object().unwrap().clone()))
        .await
        .unwrap();
    assert_eq!(value(&mut peer).await, delta);
    assert!(!list.is_closed());
    let reset = json!({"type":"session_list_reset","generation":1,"seq":2});
    list.send(Ok(reset.as_object().unwrap().clone()))
        .await
        .unwrap();
    assert_eq!(value(&mut peer).await, reset);
    timeout(WAIT, list.closed()).await.unwrap();
    assert!(!connection.closed.is_cancelled());
    assert_eq!(gateway.registry.metrics().backlog_exceeded, 0);
    gateway.end().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reassembled_event_can_cross_the_old_server_limit() {
    let gateway = Harness::start(Limits::default(), None, None).await;
    let (mut peer, _) = gateway.peer("?client_id=large", "user").await;
    let content = format!("{}汉\"", "x".repeat(64 * 1024 * 1024));
    gateway
        .registry
        .publish(
            Audience::Client("large".into()),
            record("sync_session", Some("s1"), content.clone()),
        )
        .unwrap();
    let mut assembled = String::new();
    let mut id = None;
    for index in 0.. {
        let message = next(&mut peer).await;
        let text = message.to_text().unwrap();
        assert!(text.len() <= super::wire::SOFT_FRAME_BYTES);
        let part: Value = serde_json::from_str(text).unwrap();
        assert_eq!(part["type"], "_chunk");
        assert_eq!(part["of_type"], "sync_session");
        assert_eq!(&part["id"], id.get_or_insert_with(|| part["id"].clone()));
        assert_eq!(part["index"], index);
        assembled.push_str(part["data"].as_str().unwrap());
        if part["count"] == index + 1 {
            break;
        }
    }
    assert_eq!(
        serde_json::from_str::<Value>(&assembled).unwrap()["content"],
        content
    );
    assert_eq!(gateway.registry.metrics().backlog_exceeded, 0);
    gateway.end().await;
}

#[tokio::test]
async fn failed_subscription_is_visible_and_cancels_its_real_connection() {
    let gateway = Harness::start(Limits::default(), None, None).await;
    for wrong_session in [true, false] {
        let (mut peer, hello) = gateway.peer("", "user").await;
        let connection = gateway
            .registry
            .lookup(hello["client_id"].as_str().unwrap())
            .unwrap();
        let (sender, events) = items();
        gateway
            .registry
            .bind_session(
                &connection.key,
                EventSubscription {
                    session_id: "s1".into(),
                    events,
                },
            )
            .unwrap();
        sender
            .send(Ok(record("llm_call_finished", Some("s1"), "internal")))
            .await
            .unwrap();
        let event = if wrong_session {
            Ok(record("text", Some("s2"), "must not leak"))
        } else {
            Err(GatewayError::new(ErrorKind::Lagged, "producer fell behind"))
        };
        sender.send(event).await.unwrap();
        let Message::Close(Some(close)) = next(&mut peer).await else {
            panic!("expected failed subscription close");
        };
        assert_eq!(u16::from(close.code), 1011);
        assert_eq!(close.reason, "session subscription ended");
        assert!(connection.closed.is_cancelled());
    }
    gateway.end().await;
}

#[cfg(unix)]
#[tokio::test]
async fn real_runtime_route_records_frames_and_rejects_failed_host_attachment() {
    use crate::boundary::config::{ConfigSnapshot, ConfigSource, Paths};
    use crate::platform::{AccessMode, AuthPolicy, RequestPolicy, app_router, serve};

    struct Config;
    impl ConfigSource for Config {
        fn snapshot(&self) -> Result<Arc<dyn ConfigSnapshot>> {
            Err(GatewayError::new(
                ErrorKind::Unavailable,
                "no telemetry config needed",
            ))
        }
    }
    struct UnavailableHost;
    impl ToolHosts for UnavailableHost {
        fn attach(&self, _: &str, _: Arc<dyn ToolHostWriter>) -> Result<()> {
            Err(GatewayError::new(
                ErrorKind::Unavailable,
                "host owner unavailable",
            ))
        }
        fn complete(&self, _: &str, _: RemoteResult) -> Result<()> {
            unreachable!()
        }
        fn detach(&self, _: &str, _: &str) {
            unreachable!()
        }
    }

    let directory = tempfile::tempdir().unwrap();
    let paths = Paths {
        core: directory.path().join("core"),
        sessions: directory.path().join("sessions"),
    };
    let stop = CancellationToken::new();
    let storage = crate::storage::open(paths, stop.child_token())
        .await
        .unwrap();
    let ops = crate::services::ops::Ops::new(
        Arc::new(Config),
        storage.db,
        storage.usage_reads,
        storage.audit_writer.clone(),
        storage.audit_witness.clone(),
    )
    .unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let auth = Arc::new(AuthPolicy::default());
    let policy = RequestPolicy::new(
        "127.0.0.1".into(),
        vec![],
        Arc::new(move || Ok(AccessMode::Operational(auth.clone()))),
    );
    let registry = process_registry();
    let ws = runtime_route(
        Dependencies {
            authenticate: policy.ws_authorizer(),
            sessions: None,
            tool_hosts: Some(Arc::new(UnavailableHost)),
        },
        registry.clone(),
        ops.metrics.clone(),
    );
    let server = tokio::spawn(serve(
        listener,
        app_router(policy, stop.clone(), vec![ws]),
        stop.clone(),
    ));
    let address = format!("ws://{address}/ws");
    let (mut rejected, _) = connect_async(format!("{address}?client_id=declared"))
        .await
        .unwrap();
    let Message::Close(Some(close)) = next(&mut rejected).await else {
        panic!("expected attachment failure");
    };
    assert_eq!(u16::from(close.code), 1011);
    assert!(registry.lookup("declared").is_err());

    let (mut client, _) = connect_async(&address).await.unwrap();
    let hello = value(&mut client).await;
    assert_eq!(hello["type"], "connected");
    client.send(Message::text("{")).await.unwrap();
    client.send(Message::text("[]")).await.unwrap();
    assert_eq!(value(&mut client).await["type"], "error");
    let mut stats = String::new();
    registry.queue_samples(&mut stats);
    assert!(stats.contains("wing_ws_queue_reserved_bytes"));
    registry
        .publish(
            Audience::Client(hello["client_id"].as_str().unwrap().into()),
            record("text", None, "x".repeat(9 * 1024 * 1024)),
        )
        .unwrap();
    loop {
        let part = value(&mut client).await;
        assert_eq!(part["type"], "_chunk");
        if part["index"].as_u64().unwrap() + 1 == part["count"].as_u64().unwrap() {
            break;
        }
    }
    client
        .send(Message::Binary(vec![1, 2].into()))
        .await
        .unwrap();
    let Message::Close(Some(close)) = next(&mut client).await else {
        panic!("expected text-only close");
    };
    assert_eq!(u16::from(close.code), 1003);

    stop.cancel();
    timeout(WAIT, server).await.unwrap().unwrap().unwrap();
    registry.shutdown().await.unwrap();
    storage.shutdown.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_fenced_burst_uses_optional_same_socket_progress() {
    let gateway = Harness::start(Limits::default(), None, None).await;
    for id in ["confirms", "silent", "disconnects"] {
        let (mut peer, _) = gateway.peer(&format!("?client_id={id}"), "user").await;
        let key = gateway.registry.lookup(id).unwrap().key;
        let audience = Audience::Client(id.into());
        gateway
            .registry
            .publish(
                audience.clone(),
                record("text", Some("s1"), "x".repeat(72 * 1024)),
            )
            .unwrap();
        let mut terminal = record("aside_done", Some("s1"), "terminal");
        let fence = gateway
            .registry
            .fence_delivery(
                &mut terminal,
                std::slice::from_ref(&key),
                Instant::now() + WAIT,
            )
            .unwrap();
        gateway
            .registry
            .publish(audience.clone(), terminal)
            .unwrap();
        assert_eq!(value(&mut peer).await["type"], "text");
        assert_eq!(value(&mut peer).await["content"], "terminal");
        let Message::Ping(token) = next(&mut peer).await else {
            panic!("the progress Ping must follow the terminal frame");
        };
        assert_eq!(token.len(), 16);
        if id == "disconnects" {
            drop(peer);
            timeout(WAIT, fence).await.unwrap().unwrap();
            continue;
        }
        if id == "confirms" {
            peer.flush().await.unwrap();
        }
        timeout(WAIT, fence).await.unwrap().unwrap();
        if id == "silent" {
            // Reading the next frame can flush tungstenite's buffered Pong, after the fallback.
            let mut next_terminal = record("aside_done", Some("s1"), "next terminal");
            let fence = gateway
                .registry
                .fence_delivery(&mut next_terminal, &[key], Instant::now() + WAIT)
                .unwrap();
            gateway
                .registry
                .publish(
                    audience.clone(),
                    record("text", Some("s1"), "y".repeat(72 * 1024)),
                )
                .unwrap();
            gateway
                .registry
                .publish(audience.clone(), next_terminal)
                .unwrap();
            gateway
                .registry
                .publish(audience, record("text", Some("s1"), "after"))
                .unwrap();
            assert_eq!(value(&mut peer).await["type"], "text");
            assert_eq!(value(&mut peer).await["content"], "next terminal");
            assert_eq!(value(&mut peer).await["content"], "after");
            timeout(WAIT, fence).await.unwrap().unwrap();
        }
    }
    gateway.end().await;
}

#[tokio::test]
async fn the_257th_tcp_peer_enters_business_while_other_connections_remain_open() {
    let (posted, mut posts) = mpsc::unbounded_channel();
    let gateway = Harness::start(
        Limits::default(),
        Some(Arc::new(Sessions { posted, gate: None })),
        None,
    )
    .await;
    let mut held = Vec::new();
    for _ in 0..256 {
        held.push(gateway.peer("", "user").await.0);
    }
    let (mut later, _) = gateway.peer("", "user").await;
    send(
        &mut later,
        json!({"session_id":"s1","request_id":"later","content":"entered"}),
    )
    .await;
    let posted = timeout(WAIT, posts.recv()).await.unwrap().unwrap();
    assert_eq!(posted.context.request_id, "later");
    assert_eq!(posted.content, "entered");
    assert_eq!(gateway.registry.metrics().visible_clients, 257);
    drop(held);
    gateway.end().await;
}

#[tokio::test]
async fn queued_tcp_inputs_pass_old_byte_and_slot_limits_while_another_peer_posts() {
    use tokio::sync::{Semaphore, oneshot};

    struct HeldPosts {
        next: Semaphore,
        entered: mpsc::UnboundedSender<InboundMessage>,
        cancelled: Mutex<Option<oneshot::Sender<()>>>,
    }

    #[async_trait::async_trait]
    impl SessionPort for HeldPosts {
        async fn post(&self, message: InboundMessage, cancel: &CancellationToken) -> Result<()> {
            struct CancelOnDrop(CancellationToken, Option<oneshot::Sender<()>>);
            impl Drop for CancelOnDrop {
                fn drop(&mut self) {
                    if self.0.is_cancelled()
                        && let Some(signal) = self.1.take()
                    {
                        let _ = signal.send(());
                    }
                }
            }
            let held = message.context.session_id == "held";
            let signal = if message.context.request_id == "cancel" {
                self.cancelled.lock().unwrap().take()
            } else {
                None
            };
            let _cancelled = CancelOnDrop(cancel.clone(), signal);
            self.entered.send(message).unwrap();
            if held {
                self.next.acquire().await.unwrap().forget();
            }
            Ok(())
        }
        async fn interrupt(&self, _: &str, _: &CancellationToken) -> Result<()> {
            unreachable!()
        }
        async fn subscribe(
            &self,
            _: SessionSubscription,
            _: CancellationToken,
        ) -> Result<EventSubscription> {
            unreachable!()
        }
    }

    let (entered, mut posts) = mpsc::unbounded_channel();
    let (cancelled, cancellation) = oneshot::channel();
    let sessions = Arc::new(HeldPosts {
        next: Semaphore::new(0),
        entered,
        cancelled: Mutex::new(Some(cancelled)),
    });
    let gateway = Harness::start(Limits::default(), Some(sessions.clone()), None).await;
    let (mut blocked, _) = gateway.peer("?client_id=blocked", "user").await;
    let (mut other, _) = gateway.peer("", "user").await;
    send(
        &mut blocked,
        json!({"session_id":"held","request_id":"first","content":"first"}),
    )
    .await;
    assert_eq!(
        timeout(WAIT, posts.recv()).await.unwrap().unwrap().content,
        "first"
    );
    blocked.send(Message::Ping(vec![7].into())).await.unwrap();
    assert_eq!(next(&mut blocked).await, Message::Pong(vec![7].into()));
    let (sending, started) = oneshot::channel();
    let inputs = tokio::spawn(async move {
        sending.send(()).unwrap();
        let chunk = "x".repeat(12 * 1024 * 1024);
        for index in 0..34 {
            let content = if index < 3 { &chunk } else { "small" };
            send(&mut blocked, json!({"session_id":"held","request_id":format!("queued-{index}"),"content":content})).await;
        }
        blocked
    });
    started.await.unwrap();
    send(
        &mut other,
        json!({"session_id":"other","request_id":"independent","content":"entered"}),
    )
    .await;
    assert_eq!(
        timeout(WAIT, posts.recv())
            .await
            .unwrap()
            .unwrap()
            .context
            .request_id,
        "independent"
    );
    assert!(posts.try_recv().is_err());
    sessions.next.add_permits(35);
    for index in 0..34 {
        let posted = timeout(WAIT, posts.recv()).await.unwrap().unwrap();
        assert_eq!(posted.context.request_id, format!("queued-{index}"));
        if index < 3 {
            assert_eq!(posted.content.len(), 12 * 1024 * 1024);
            assert!(posted.content.bytes().all(|byte| byte == b'x'));
        } else {
            assert_eq!(posted.content, "small");
        }
    }
    let mut blocked = timeout(WAIT, inputs).await.unwrap().unwrap();
    let connection = gateway.registry.lookup("blocked").unwrap();
    send(
        &mut blocked,
        json!({"session_id":"held","request_id":"cancel","content":"last"}),
    )
    .await;
    assert_eq!(
        timeout(WAIT, posts.recv()).await.unwrap().unwrap().content,
        "last"
    );
    drop(blocked);
    timeout(WAIT, cancellation).await.unwrap().unwrap();
    assert!(connection.closed.is_cancelled());
    gateway.end().await;
}

#[tokio::test]
async fn default_inbound_limit_applies_to_the_reassembled_message() {
    use tokio_tungstenite::tungstenite::protocol::frame::{
        Frame,
        coding::{Data, OpCode},
    };

    let (posted, mut posts) = mpsc::unbounded_channel();
    let gateway = Harness::start(
        Limits::default(),
        Some(Arc::new(Sessions { posted, gate: None })),
        None,
    )
    .await;
    let (mut peer, _) = gateway.peer("", "user").await;
    let prefix = r#"{"session_id":"s1","content":""#;
    let suffix = "\"}";
    let limit = super::wire::HARD_FRAME_BYTES;
    let data = format!(
        "{prefix}{}{suffix}",
        "x".repeat(limit - prefix.len() - suffix.len())
    );
    let (head, tail) = data.as_bytes().split_at(limit / 2);
    for (code, data, fin) in [(Data::Text, head, false), (Data::Continue, tail, true)] {
        timeout(
            WAIT,
            peer.send(Message::Frame(Frame::message(
                data.to_vec(),
                OpCode::Data(code),
                fin,
            ))),
        )
        .await
        .unwrap()
        .unwrap();
    }
    assert_eq!(
        timeout(WAIT, posts.recv())
            .await
            .unwrap()
            .unwrap()
            .content
            .len(),
        limit - prefix.len() - suffix.len()
    );
    peer.send(Message::Frame(Frame::message(
        vec![b'x'; limit / 2],
        OpCode::Data(Data::Text),
        false,
    )))
    .await
    .unwrap();
    let MaybeTlsStream::Plain(socket) = peer.get_mut() else {
        unreachable!()
    };
    use tokio::io::AsyncWriteExt as _;
    // The oversized continuation has a complete length declaration and no mask or payload yet.
    socket.write_all(&[0x80, 0xff]).await.unwrap();
    socket
        .write_all(&((limit / 2 + 1) as u64).to_be_bytes())
        .await
        .unwrap();
    let Message::Close(Some(close)) = next(&mut peer).await else {
        panic!("expected oversized message close");
    };
    assert_eq!(u16::from(close.code), 1009);
    assert!(posts.try_recv().is_err());
    gateway.end().await;
}

#[tokio::test]
async fn deeply_nested_unknown_input_fields_do_not_prevent_dispatch() {
    let (posted, mut posts) = mpsc::unbounded_channel();
    let gateway = Harness::start(
        Limits::default(),
        Some(Arc::new(Sessions { posted, gate: None })),
        None,
    )
    .await;
    let (mut peer, _) = gateway.peer("", "user").await;
    let nested = format!("{}0{}", "[".repeat(200), "]".repeat(200));
    let media = format!(
        r#"{{"id":"attachment","mime":"image/png","bytes":2,"width":3,"height":4,"extra":{nested}}}"#
    );
    let input =
        format!(r#"{{"session_id":"s1","content":"kept","extra":{nested},"media":[{media}]}}"#);
    peer.send(Message::text(input)).await.unwrap();
    let message = timeout(WAIT, posts.recv()).await.unwrap().unwrap();
    assert_eq!(message.content, "kept");
    assert_eq!(message.media[0].id, "attachment");
    gateway.end().await;
}

#[tokio::test]
async fn keepalive_tracks_matching_pongs_and_recycles_an_unresponsive_peer() {
    let gateway = Harness::start(
        Limits {
            ping_interval: Duration::from_millis(40),
            ping_timeout: Duration::from_millis(500),
            ..Limits::default()
        },
        None,
        None,
    )
    .await;
    let (mut peer, _) = gateway.peer("?client_id=heartbeat", "user").await;
    let connection = gateway.registry.lookup("heartbeat").unwrap();
    let Message::Ping(first) = next(&mut peer).await else {
        panic!("expected keepalive ping");
    };
    peer.flush().await.unwrap();
    let Message::Ping(second) = next(&mut peer).await else {
        panic!("expected next keepalive ping");
    };
    assert_ne!(first, second);
    // A user-sent Pong replaces the automatic answer queued for the second Ping.
    peer.send(Message::Pong(first)).await.unwrap();
    timeout(WAIT, connection.closed.cancelled()).await.unwrap();
    let Message::Close(Some(close)) = next(&mut peer).await else {
        panic!("expected keepalive close");
    };
    assert_eq!(u16::from(close.code), 1011);
    assert_eq!(close.reason, "keepalive ping timeout");
    gateway.end().await;
}

#[tokio::test]
async fn a_timed_out_partial_event_is_abandoned_and_its_identity_can_reconnect() {
    let gateway = Harness::start(
        Limits {
            write_timeout: Duration::from_millis(400),
            ..Limits::default()
        },
        None,
        None,
    )
    .await;
    let (mut peer, _) = gateway.peer("?client_id=stalled", "user").await;
    let old = gateway.registry.lookup("stalled").unwrap();
    let mut event = record("text", None, "a".repeat(12 * 1024 * 1024));
    let delivery = gateway
        .registry
        .fence_delivery(
            &mut event,
            std::slice::from_ref(&old.key),
            Instant::now() + WAIT,
        )
        .unwrap();
    gateway
        .registry
        .publish(Audience::Client("stalled".into()), event)
        .unwrap();
    let MaybeTlsStream::Plain(socket) = peer.get_ref() else {
        unreachable!();
    };
    assert_eq!(
        timeout(WAIT, socket.peek(&mut [0])).await.unwrap().unwrap(),
        1
    );
    timeout(WAIT, old.closed.cancelled()).await.unwrap();
    let (mut replacement, _) = gateway.peer("?client_id=stalled", "user").await;
    let fresh = gateway.registry.lookup("stalled").unwrap();
    assert_ne!(old.key, fresh.key);
    assert_eq!(gateway.registry.metrics().write_timeout, 1);
    assert_eq!(delivery.await.unwrap_err().kind, ErrorKind::TimedOut);
    assert_abandoned_frame(&mut peer).await;
    drop(peer);
    gateway
        .registry
        .publish(
            Audience::Client("stalled".into()),
            record("text", None, "fresh"),
        )
        .unwrap();
    assert_eq!(value(&mut replacement).await["content"], "fresh");
    gateway.end().await;
}

#[tokio::test]
async fn direct_tool_writes_are_not_rejected_by_the_event_frame_or_backlog_limits() {
    use tokio_tungstenite::connect_async_with_config;

    let hosts = Arc::new(Hosts::default());
    let gateway = Harness::start(
        Limits {
            outbound_bytes: 1024,
            ..Limits::default()
        },
        None,
        Some(hosts.clone()),
    )
    .await;
    let mut request = format!("ws://{}/ws?client_id=large-tool", gateway.address)
        .into_client_request()
        .unwrap();
    request
        .headers_mut()
        .insert("x-test-role", "tool_runtime".parse().unwrap());
    let mut peer = connect_async_with_config(
        request,
        Some(WebSocketConfig::default().max_frame_size(None)),
        false,
    )
    .await
    .unwrap()
    .0;
    assert_eq!(value(&mut peer).await["type"], "connected");
    let writer = hosts.attached.lock().unwrap()["large-tool"].clone();
    let content = "a".repeat(wire::HARD_FRAME_BYTES);
    let receipt = writer
        .try_send(remote(
            "large",
            Instant::now() + WAIT,
            CancellationToken::new(),
            json!({"input":content}),
        ))
        .unwrap();
    let message = value(&mut peer).await;
    assert_eq!(message["type"], "tool_call_request");
    assert_eq!(message["call_id"], "large");
    assert_eq!(message["arguments"]["input"], content);
    timeout(WAIT, receipt).await.unwrap().unwrap().unwrap();
    assert_eq!(gateway.registry.metrics().backlog_exceeded, 0);
    gateway.end().await;
}

#[tokio::test]
async fn hard_event_safety_net_skips_an_oversized_frame_without_closing_the_peer() {
    let gateway = Harness::start(Limits::default(), None, None).await;
    let (mut peer, _) = gateway.peer("?client_id=frames", "user").await;
    let key = gateway.registry.lookup("frames").unwrap().key;
    let kind = "x".repeat(wire::HARD_FRAME_BYTES);
    let mut oversized = record(&kind, None, "unreachable on the normal event envelope");
    let written = gateway
        .registry
        .fence_delivery(&mut oversized, &[key], Instant::now() + WAIT)
        .unwrap();
    gateway
        .registry
        .publish(Audience::Client("frames".into()), oversized)
        .unwrap();
    gateway
        .registry
        .publish(
            Audience::Client("frames".into()),
            record("text", None, "next"),
        )
        .unwrap();
    assert_eq!(value(&mut peer).await["content"], "next");
    assert_eq!(written.await.unwrap_err().kind, ErrorKind::Unavailable);
    assert_eq!(gateway.registry.metrics().backlog_exceeded, 0);
    gateway.end().await;
}

async fn assert_abandoned_frame(peer: &mut Peer) {
    let next = timeout(WAIT, peer.next()).await.unwrap();
    assert!(
        matches!(
            next,
            None | Some(Err(WsError::Protocol(_) | WsError::Io(_)))
        ),
        "abandoned partial frame became visible: {next:?}"
    );
}

#[tokio::test]
async fn queued_single_frame_events_give_a_dual_use_peer_a_tool_write_opportunity() {
    let hosts = Arc::new(Hosts::default());
    let gateway = Harness::start(Limits::default(), None, Some(hosts.clone())).await;
    let (mut peer, _) = gateway.peer("?client_id=tool-1", "user").await;
    let (mut independent, _) = gateway.peer("?client_id=independent", "user").await;
    let writer = hosts.attached.lock().unwrap()["tool-1"].clone();
    let publish = |index: usize| {
        gateway
            .registry
            .publish(
                Audience::Client("tool-1".into()),
                record("text", None, index.to_string()),
            )
            .unwrap();
    };
    for index in 0..16 {
        publish(index);
    }
    let receipt = writer
        .try_send(remote(
            "ordinary-load",
            Instant::now() + WAIT,
            CancellationToken::new(),
            json!({}),
        ))
        .unwrap();
    for index in 16..512 {
        publish(index);
    }
    let pending = gateway.registry.metrics().pending_bytes;
    assert!(pending > 0 && pending < queue::MAX_PENDING_EVENT_BYTES);
    gateway
        .registry
        .publish(
            Audience::Client("independent".into()),
            record("text", None, "independent"),
        )
        .unwrap();
    assert_eq!(value(&mut independent).await["content"], "independent");

    let mut seen = 0;
    loop {
        let frame = value(&mut peer).await;
        if frame["type"] == "tool_call_request" {
            assert_eq!(frame["call_id"], "ordinary-load");
            break;
        }
        assert!(seen < 16, "later ordinary events overtook the queued tool");
        assert_eq!(frame["content"], seen.to_string());
        seen += 1;
    }
    receipt.await.unwrap().unwrap();
    peer.send(Message::Text(json!({
        "type": "tool_call_result", "call_id": "ordinary-load", "result": "ok", "is_error": false,
    }).to_string().into())).await.unwrap();
    for index in seen..512 {
        assert_eq!(value(&mut peer).await["content"], index.to_string());
    }
    independent
        .send(Message::Ping(b"independent".to_vec().into()))
        .await
        .unwrap();
    assert_eq!(
        next(&mut independent).await,
        Message::Pong(b"independent".to_vec().into())
    );
    gateway.end().await;
}

#[tokio::test]
async fn a_cancelled_publication_turn_releases_ordered_global_and_directed_frames() {
    let gateway = Harness::start(Limits::default(), None, None).await;
    let (mut peer, _) = gateway.peer("?client_id=ordered", "user").await;
    let (mut independent, _) = gateway.peer("?client_id=independent", "user").await;
    let key = gateway.registry.lookup("ordered").unwrap().key;
    let cancelled = gateway.registry.socket_order(&key).unwrap().reserve();
    gateway
        .registry
        .publish(Audience::Global, record("text", None, "global"))
        .unwrap();
    gateway
        .registry
        .publish(
            Audience::Client("ordered".into()),
            record("text", None, "directed"),
        )
        .unwrap();
    assert_eq!(value(&mut independent).await["content"], "global");
    peer.send(Message::Ping(
        b"still independent of control".to_vec().into(),
    ))
    .await
    .unwrap();
    assert_eq!(
        next(&mut peer).await,
        Message::Pong(b"still independent of control".to_vec().into())
    );
    assert!(gateway.registry.metrics().pending_bytes > 0);
    drop(cancelled);
    assert_eq!(value(&mut peer).await["content"], "global");
    assert_eq!(value(&mut peer).await["content"], "directed");
    gateway.end().await;
}

#[tokio::test]
async fn keepalive_and_tool_dispatch_run_between_frames_after_a_slow_write() {
    let hosts = Arc::new(Hosts::default());
    let gateway = Harness::start(
        Limits {
            ping_interval: Duration::from_millis(50),
            ping_timeout: Duration::from_secs(2),
            ..Limits::default()
        },
        None,
        Some(hosts.clone()),
    )
    .await;
    let (mut peer, _) = gateway.peer("?client_id=mixed", "user").await;
    let target = gateway.registry.lookup("mixed").unwrap();
    gateway
        .registry
        .publish(
            Audience::Client("mixed".into()),
            record("sync_session", None, "x".repeat(22 * 1024 * 1024)),
        )
        .unwrap();
    let MaybeTlsStream::Plain(socket) = peer.get_ref() else {
        unreachable!();
    };
    assert_eq!(
        timeout(WAIT, socket.peek(&mut [0])).await.unwrap().unwrap(),
        1
    );
    let receipt = hosts.attached.lock().unwrap()["mixed"]
        .try_send(remote(
            "between",
            Instant::now() + WAIT,
            CancellationToken::new(),
            json!({}),
        ))
        .unwrap();
    assert!(
        timeout(Duration::from_millis(250), target.closed.cancelled())
            .await
            .is_err()
    );
    let first = value(&mut peer).await;
    assert_eq!(first["index"], 0);
    let Message::Ping(_) = next(&mut peer).await else {
        panic!("keepalive must run between complete frames");
    };
    peer.flush().await.unwrap();
    let request = value(&mut peer).await;
    assert_eq!(request["call_id"], "between");
    receipt.await.unwrap().unwrap();
    for index in 1..first["count"].as_u64().unwrap() {
        assert_eq!(value(&mut peer).await["index"], index);
    }
    assert!(!target.closed.is_cancelled());
    gateway.end().await;
}

#[tokio::test]
async fn shutdown_fence_waits_past_the_old_deadline_for_an_admitted_tcp_event() {
    let gateway = Harness::start(Limits::default(), None, None).await;
    let (mut peer, _) = gateway.peer("?client_id=drain", "user").await;
    let target = gateway.registry.lookup("drain").unwrap();
    let mut terminal = record("turn_result", None, "x".repeat(12 * 1024 * 1024));
    let mut fence = gateway
        .registry
        .fence_delivery(&mut terminal, &[target.key], Instant::now() + WAIT)
        .unwrap();
    gateway
        .registry
        .publish(Audience::Client("drain".into()), terminal)
        .unwrap();
    let MaybeTlsStream::Plain(socket) = peer.get_ref() else {
        unreachable!();
    };
    assert_eq!(
        timeout(WAIT, socket.peek(&mut [0])).await.unwrap().unwrap(),
        1
    );
    gateway.stop.cancel();
    target.closed.cancelled().await;
    assert!(
        timeout(Duration::from_millis(650), &mut fence)
            .await
            .is_err()
    );
    let first = value(&mut peer).await;
    assert_eq!(first["index"], 0);
    for index in 1..first["count"].as_u64().unwrap() {
        assert_eq!(value(&mut peer).await["index"], index);
    }
    timeout(WAIT, fence).await.unwrap().unwrap();
    assert!(
        matches!(next(&mut peer).await, Message::Close(Some(close)) if u16::from(close.code) == 1001)
    );
    gateway.end().await;
}

#[tokio::test]
async fn list_subscription_sends_and_counts_compact_ascii_frames() {
    let gateway = Harness::start(Limits::default(), None, None).await;
    let (mut peer, _) = gateway.peer("?client_id=ascii-list", "user").await;
    let key = gateway.registry.lookup("ascii-list").unwrap().key;
    let (send, frames) = items();
    gateway.registry.bind_list(&key, 1, frames).unwrap();
    let frame =
        json!({"type":"session_list_changed","generation":1,"seq":1,"upsert":["é😀\u{7f}"]});
    send.send(Ok(frame.as_object().unwrap().clone()))
        .await
        .unwrap();
    let text = next(&mut peer).await.into_text().unwrap();
    assert_eq!(
        text.as_str(),
        concat!(
            r#"{"type":"session_list_changed","generation":1,"seq":1,"upsert":["\u00e9\ud83d\ude00"#,
            "\u{7f}",
            r#""]}"#
        )
    );
    assert_eq!(serde_json::from_str::<Value>(&text).unwrap(), frame);
    gateway.end().await;
}

#[tokio::test]
async fn the_python_integer_limit_applies_even_to_ignored_request_fields() {
    let (posted, mut posts) = mpsc::unbounded_channel();
    let gateway = Harness::start(
        Limits::default(),
        Some(Arc::new(Sessions { posted, gate: None })),
        None,
    )
    .await;
    let (mut peer, _) = gateway.peer("?client_id=integer", "user").await;
    let key = gateway.registry.lookup("integer").unwrap();
    let allowed = "1".repeat(4300);
    let too_long = format!("{allowed}1");
    for value in [
        allowed,
        format!("-{too_long}.0"),
        format!(r#""{too_long}""#),
    ] {
        let request = format!(r#"{{"session_id":"s1","content":"accepted","unknown":[{value}]}}"#);
        peer.send(Message::text(request)).await.unwrap();
        assert_eq!(
            timeout(WAIT, posts.recv()).await.unwrap().unwrap().content,
            "accepted"
        );
    }
    let request = format!(r#"{{"session_id":"s1","content":"rejected","unknown":[-{too_long}]}}"#);
    peer.send(Message::text(request)).await.unwrap();
    timeout(WAIT, key.closed.cancelled()).await.unwrap();
    assert_abandoned_frame(&mut peer).await;
    assert!(posts.try_recv().is_err());
    gateway.end().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn real_tcp_accepts_exact_event_bytes_and_recycles_one_byte_over() {
    let gateway = Harness::start(Limits::default(), None, None).await;
    for (id, extra) in [("exact", 0), ("overflow", 1)] {
        let mut request = format!("ws://{}/ws?client_id={id}", gateway.address)
            .into_client_request()
            .unwrap();
        if extra != 0 {
            request.headers_mut().insert(
                "sec-websocket-extensions",
                "permessage-deflate".parse().unwrap(),
            );
        }
        let (mut peer, response) = connect_async(request).await.unwrap();
        assert_eq!(
            response.headers().contains_key("sec-websocket-extensions"),
            extra != 0
        );
        assert_eq!(value(&mut peer).await["type"], "connected");
        let target = gateway.registry.lookup(id).unwrap();
        let bulk = record("text", None, "x".repeat(7 * 1024 * 1024));
        let fixed = encode(
            &Payload::Event(record("text", None, "")),
            wire::SOFT_FRAME_BYTES,
        )
        .unwrap()[0]
            .len();
        let per_event = bulk.fields["content"].as_str().unwrap().len() + fixed;
        let publish = |event| gateway.registry.publish(Audience::Client(id.into()), event);
        publish(bulk.clone()).unwrap();
        let MaybeTlsStream::Plain(socket) = peer.get_ref() else {
            unreachable!()
        };
        assert_eq!(
            timeout(WAIT, socket.peek(&mut [0])).await.unwrap().unwrap(),
            1
        );
        for _ in 1..18 {
            publish(bulk.clone()).unwrap();
        }
        let cap = queue::MAX_PENDING_EVENT_BYTES;
        assert_eq!(gateway.registry.metrics().pending_bytes, 18 * per_event);
        let tail = "x".repeat(cap + extra - 18 * per_event - fixed);
        let final_result = publish(record("text", None, tail));
        if extra == 0 {
            final_result.unwrap();
            assert_eq!(gateway.registry.metrics().pending_bytes, cap);
            assert!(!target.closed.is_cancelled());
        } else {
            assert_eq!(final_result.unwrap_err().kind, ErrorKind::Overloaded);
            assert_eq!(value(&mut peer).await["content"], bulk.fields["content"]);
            assert_backlog_close(&mut peer).await;
        }
        drop(peer);
        timeout(WAIT, target.closed.cancelled()).await.unwrap();
    }
    assert_eq!(gateway.registry.metrics().backlog_exceeded, 1);
    gateway.end().await;
}

#[tokio::test]
async fn a_started_event_can_finish_before_backlog_close_without_flushing_the_queue() {
    let gateway = Harness::start(
        Limits {
            outbound_bytes: 12 * 1024 * 1024,
            ..Limits::default()
        },
        None,
        None,
    )
    .await;
    let (mut slow, _) = gateway.peer("?client_id=backlog-partial", "user").await;
    let (mut healthy, _) = gateway.peer("?client_id=backlog-healthy", "user").await;
    let old = gateway.registry.lookup("backlog-partial").unwrap();
    let terminated = gateway.registry.termination(&old.key).unwrap();
    let target = Audience::Client("backlog-partial".into());
    let text = "a".repeat(7 * 1024 * 1024);
    gateway
        .registry
        .publish(target.clone(), record("text", None, &text))
        .unwrap();
    let MaybeTlsStream::Plain(socket) = slow.get_ref() else {
        unreachable!()
    };
    assert_eq!(
        timeout(WAIT, socket.peek(&mut [0])).await.unwrap().unwrap(),
        1
    );
    assert!(gateway.registry.metrics().pending_bytes > 7 * 1024 * 1024);
    gateway
        .registry
        .publish(
            target.clone(),
            record("text", None, "queued, never started"),
        )
        .unwrap();
    assert_eq!(
        gateway
            .registry
            .publish(target, record("text", None, "b".repeat(6 * 1024 * 1024)))
            .unwrap_err()
            .kind,
        ErrorKind::Overloaded
    );
    assert!(old.closed.is_cancelled());
    gateway
        .registry
        .publish(
            Audience::Client("backlog-healthy".into()),
            record("text", None, "unaffected"),
        )
        .unwrap();
    assert_eq!(value(&mut healthy).await["content"], "unaffected");
    assert_eq!(
        value(&mut slow).await["content"].as_str(),
        Some(text.as_str())
    );
    assert_backlog_close(&mut slow).await;
    timeout(WAIT, terminated.cancelled()).await.unwrap();
    let (mut fresh, _) = gateway.peer("?client_id=backlog-partial", "user").await;
    assert_ne!(
        old.key,
        gateway.registry.lookup("backlog-partial").unwrap().key
    );
    fresh.close(None).await.unwrap();
    gateway.end().await;
}

async fn assert_backlog_close(peer: &mut Peer) {
    let Message::Close(Some(close)) = next(peer).await else {
        panic!("expected Close after the started frame");
    };
    assert_eq!(u16::from(close.code), 1013);
    assert_eq!(close.reason, "slow consumer");
    peer.flush().await.unwrap();
}

#[tokio::test]
async fn clean_backlog_close_accepts_the_peers_echo_after_unregistering_the_identity() {
    let gateway = Harness::start(
        Limits {
            outbound_bytes: 8,
            ..Limits::default()
        },
        None,
        None,
    )
    .await;
    let (mut peer, _) = gateway.peer("?client_id=closing", "user").await;
    assert_eq!(
        gateway
            .registry
            .publish(
                Audience::Client("closing".into()),
                record("text", None, "overflow")
            )
            .unwrap_err()
            .kind,
        ErrorKind::Overloaded
    );
    let Message::Close(Some(close)) = next(&mut peer).await else {
        panic!("expected a clean close frame");
    };
    assert_eq!(u16::from(close.code), 1013);
    assert!(gateway.registry.lookup("closing").is_err());
    let mut shutdown = Box::pin(gateway.registry.shutdown());
    assert!(futures_util::poll!(&mut shutdown).is_pending());
    peer.flush().await.unwrap();
    timeout(WAIT, shutdown).await.unwrap().unwrap();
    gateway.end().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn independent_tcp_dispatch_continues_beyond_the_old_global_input_bytes() {
    let (posted, mut posts) = mpsc::unbounded_channel();
    let gateway = Harness::start(
        Limits::default(),
        Some(Arc::new(Sessions {
            posted,
            gate: Some(Arc::new(Notify::new())),
        })),
        None,
    )
    .await;
    let large = "x".repeat(15 * 1024 * 1024);
    let mut held = Vec::new();
    for index in 0..9 {
        let (mut peer, _) = gateway.peer("", "user").await;
        send(
            &mut peer,
            json!({"session_id":"held","request_id":format!("hold-{index}"),"content":large}),
        )
        .await;
        let request = timeout(WAIT, posts.recv()).await.unwrap().unwrap();
        assert_eq!(request.context.request_id, format!("hold-{index}"));
        assert_eq!(request.content, large);
        held.push(peer);
    }
    assert!(
        gateway
            .registry
            .input_bytes
            .load(std::sync::atomic::Ordering::Relaxed)
            > 128 * 1024 * 1024
    );
    let (mut independent, _) = gateway.peer("", "user").await;
    send(
        &mut independent,
        json!({"session_id":"independent","content":"entered"}),
    )
    .await;
    assert_eq!(
        timeout(WAIT, posts.recv()).await.unwrap().unwrap().content,
        "entered"
    );
    drop((held, independent));
    let registry = gateway.registry.clone();
    gateway.end().await;
    assert_eq!(
        registry
            .input_bytes
            .load(std::sync::atomic::Ordering::Relaxed),
        0
    );
}

#[tokio::test]
async fn shutdown_can_discard_unread_events_without_a_delivery_fence() {
    let gateway = Harness::start(Limits::default(), None, None).await;
    let (mut peer, _) = gateway.peer("?client_id=unread", "user").await;
    gateway
        .registry
        .publish(
            Audience::Client("unread".into()),
            record("text", None, "x".repeat(12 * 1024 * 1024)),
        )
        .unwrap();
    let MaybeTlsStream::Plain(socket) = peer.get_ref() else {
        unreachable!();
    };
    assert_eq!(
        timeout(WAIT, socket.peek(&mut [0])).await.unwrap().unwrap(),
        1
    );
    gateway.end().await;
    assert_abandoned_frame(&mut peer).await;
}

#[tokio::test]
async fn keepalive_expires_while_an_earlier_frame_is_backpressured() {
    let gateway = Harness::start(
        Limits {
            ping_interval: Duration::from_millis(200),
            ping_timeout: Duration::from_millis(300),
            ..Limits::default()
        },
        None,
        None,
    )
    .await;
    let (mut peer, _) = gateway.peer("?client_id=keepalive-stalled", "user").await;
    let target = gateway.registry.lookup("keepalive-stalled").unwrap();
    let mut event = record("text", None, "x".repeat(12 * 1024 * 1024));
    let fence = gateway
        .registry
        .fence_delivery(&mut event, &[target.key], Instant::now() + WAIT)
        .unwrap();
    gateway
        .registry
        .publish(Audience::Client("keepalive-stalled".into()), event)
        .unwrap();
    loop {
        let MaybeTlsStream::Plain(socket) = peer.get_ref() else {
            unreachable!();
        };
        let mut op = [0];
        assert_eq!(
            timeout(WAIT, socket.peek(&mut op)).await.unwrap().unwrap(),
            1
        );
        if op[0] & 0x0f == 1 {
            break;
        }
        assert!(matches!(next(&mut peer).await, Message::Ping(_)));
        peer.flush().await.unwrap();
    }
    timeout(Duration::from_secs(2), target.closed.cancelled())
        .await
        .expect("keepalive deadline must run while the socket is backpressured");
    assert_eq!(fence.await.unwrap_err().kind, ErrorKind::Unavailable);
    assert_abandoned_frame(&mut peer).await;
    assert_eq!(gateway.registry.metrics().write_timeout, 0);
    gateway.end().await;
}

#[tokio::test]
async fn recycling_waits_for_close_echo_after_application_and_control_frames() {
    use tokio::io::AsyncWriteExt;

    let gateway = Harness::start(
        Limits {
            outbound_bytes: 8,
            ..Limits::default()
        },
        None,
        None,
    )
    .await;
    let (flow, observed) = tokio::sync::oneshot::channel();
    *gateway.registry.connection_hooks.read_flow.lock().unwrap() = Some(flow);
    let (mut peer, _) = gateway.peer("?client_id=echo-follower", "user").await;
    let flow = timeout(WAIT, observed).await.unwrap().unwrap();
    let paused = flow.pause();
    let key = gateway.registry.lookup("echo-follower").unwrap().key;
    let terminated = gateway.registry.termination(&key).unwrap();
    assert_eq!(
        gateway
            .registry
            .publish(
                Audience::Client("echo-follower".into()),
                record("text", None, "overflow")
            )
            .unwrap_err()
            .kind,
        ErrorKind::Overloaded
    );
    let Message::Close(Some(close)) = next(&mut peer).await else {
        panic!("expected 1013");
    };
    assert_eq!(u16::from(close.code), 1013);
    let (mut replacement, _) = gateway.peer("?client_id=echo-follower", "user").await;
    let MaybeTlsStream::Plain(socket) = peer.get_mut() else {
        unreachable!();
    };
    // Masked client Text and Pong followed later by a masked Close echo.
    socket
        .write_all(&[0x81, 0x81, 0, 0, 0, 0, b'x', 0x8a, 0x81, 0, 0, 0, 0, 42])
        .await
        .unwrap();
    assert!(
        timeout(Duration::from_millis(200), terminated.cancelled())
            .await
            .is_err(),
        "non-Close frame completed the old handshake"
    );
    peer.flush().await.unwrap();
    timeout(WAIT, terminated.cancelled()).await.unwrap();
    drop(paused);
    assert_ne!(gateway.registry.lookup("echo-follower").unwrap().key, key);
    replacement
        .send(Message::Ping(vec![4].into()))
        .await
        .unwrap();
    assert_eq!(next(&mut replacement).await, Message::Pong(vec![4].into()));
    gateway.end().await;
}

#[tokio::test]
async fn tool_cancelled_before_sink_poll_leaves_the_same_connection_usable() {
    let hosts = Arc::new(Hosts::default());
    let gateway = Harness::start(Limits::default(), None, Some(hosts.clone())).await;
    let (mut peer, _) = gateway.peer("?client_id=tool-before-write", "user").await;
    let key = gateway.registry.lookup("tool-before-write").unwrap().key;
    let endpoint = hosts.attached.lock().unwrap()["tool-before-write"].clone();
    let cancelled = CancellationToken::new();
    *gateway
        .registry
        .connection_hooks
        .before_tool_write
        .lock()
        .unwrap() = Some(Box::new({
        let cancelled = cancelled.clone();
        move || cancelled.cancel()
    }));
    let receipt = endpoint
        .try_send(remote(
            "cancelled",
            Instant::now() + WAIT,
            cancelled,
            json!({}),
        ))
        .unwrap();
    assert_eq!(
        timeout(WAIT, receipt)
            .await
            .unwrap()
            .unwrap()
            .unwrap_err()
            .kind,
        ErrorKind::Cancelled
    );
    assert_eq!(
        gateway.registry.lookup("tool-before-write").unwrap().key,
        key
    );
    let receipt = endpoint
        .try_send(remote(
            "next",
            Instant::now() + WAIT,
            CancellationToken::new(),
            json!({}),
        ))
        .unwrap();
    assert_eq!(value(&mut peer).await["call_id"], "next");
    timeout(WAIT, receipt).await.unwrap().unwrap().unwrap();
    gateway
        .registry
        .publish(
            Audience::Client("tool-before-write".into()),
            record("text", None, "still connected"),
        )
        .unwrap();
    assert_eq!(value(&mut peer).await["content"], "still connected");
    gateway.end().await;
}

#[tokio::test]
async fn cancelled_prestart_tool_and_decode_release_gateway_ownership() {
    use tokio::sync::oneshot;

    let (posted, mut posts) = mpsc::unbounded_channel();
    let hosts = Arc::new(Hosts::default());
    let gateway = Harness::start(
        Limits::default(),
        Some(Arc::new(Sessions { posted, gate: None })),
        Some(hosts.clone()),
    )
    .await;
    let (mut peer, _) = gateway.peer("?client_id=prestart-input", "user").await;
    let (_tool, _) = gateway
        .peer("?client_id=prestart-tool", "tool_runtime")
        .await;

    let (entered, input_started) = oneshot::channel();
    let (release_input, wait) = std::sync::mpsc::channel();
    *gateway
        .registry
        .connection_hooks
        .before_cpu_start
        .lock()
        .unwrap() = Some(Box::new(move || {
        entered.send(()).unwrap();
        let _ = wait.recv();
    }));
    send(
        &mut peer,
        json!({"session_id":"test","content":"must never reach the owner"}),
    )
    .await;
    timeout(WAIT, input_started).await.unwrap().unwrap();

    let (entered, tool_started) = oneshot::channel();
    let (release_tool, wait) = std::sync::mpsc::channel();
    *gateway
        .registry
        .connection_hooks
        .before_cpu_start
        .lock()
        .unwrap() = Some(Box::new(move || {
        entered.send(()).unwrap();
        let _ = wait.recv();
    }));
    let endpoint = hosts.attached.lock().unwrap()["prestart-tool"].clone();
    let cancelled = CancellationToken::new();
    let write = endpoint
        .try_send(remote(
            "cancelled",
            Instant::now() + WAIT,
            cancelled.clone(),
            json!({}),
        ))
        .unwrap();
    timeout(WAIT, tool_started).await.unwrap().unwrap();
    cancelled.cancel();
    assert_eq!(
        timeout(WAIT, write)
            .await
            .unwrap()
            .unwrap()
            .unwrap_err()
            .kind,
        ErrorKind::Cancelled
    );
    gateway.end().await;
    assert!(posts.try_recv().is_err());
    release_input.send(()).unwrap();
    release_tool.send(()).unwrap();
}

#[tokio::test]
async fn subscription_encoding_leaves_tcp_controls_live_and_running_work_remains_tracked() {
    use tokio::sync::oneshot;

    let (posted, mut posts) = mpsc::unbounded_channel();
    let gateway = Harness::start(
        Limits::default(),
        Some(Arc::new(Sessions { posted, gate: None })),
        None,
    )
    .await;
    let (mut peer, _) = gateway.peer("?client_id=encode-blocked", "user").await;
    let connection = gateway.registry.lookup("encode-blocked").unwrap();
    let terminated = gateway.registry.termination(&connection.key).unwrap();
    let (feed, events) = items();
    gateway
        .registry
        .bind_session(
            &connection.key,
            EventSubscription {
                session_id: "s1".into(),
                events,
            },
        )
        .unwrap();
    let (later, events) = items();
    gateway
        .registry
        .bind_session(
            &connection.key,
            EventSubscription {
                session_id: "s2".into(),
                events,
            },
        )
        .unwrap();
    let (entered, blocked) = oneshot::channel();
    let (release, wait) = std::sync::mpsc::channel();
    *gateway
        .registry
        .connection_hooks
        .before_event_encoding
        .lock()
        .unwrap() = Some(Box::new(move || {
        entered.send(()).unwrap();
        let _ = wait.recv();
    }));
    feed.send(Ok(record("text", Some("s1"), "x".repeat(9 * 1024 * 1024))))
        .await
        .unwrap();
    timeout(WAIT, blocked).await.unwrap().unwrap();
    later
        .send(Ok(record("text", Some("s2"), "second feed")))
        .await
        .unwrap();
    peer.send(Message::Ping(vec![27].into())).await.unwrap();
    assert_eq!(next(&mut peer).await, Message::Pong(vec![27].into()));
    let (mut healthy, _) = gateway.peer("", "user").await;
    send(
        &mut healthy,
        json!({"session_id":"test","content":"healthy"}),
    )
    .await;
    assert_eq!(
        timeout(WAIT, posts.recv()).await.unwrap().unwrap().content,
        "healthy"
    );
    release.send(()).unwrap();
    let first = value(&mut peer).await;
    assert_eq!(first["index"], 0);
    for index in 1..first["count"].as_u64().unwrap() {
        assert_eq!(value(&mut peer).await["index"], index);
    }
    assert_eq!(value(&mut peer).await["session_id"], "s2");

    let (entered, blocked) = oneshot::channel();
    let (release, wait) = std::sync::mpsc::channel();
    *gateway
        .registry
        .connection_hooks
        .before_event_encoding
        .lock()
        .unwrap() = Some(Box::new(move || {
        entered.send(()).unwrap();
        let _ = wait.recv();
    }));
    feed.send(Ok(record("text", Some("s1"), "running on close")))
        .await
        .unwrap();
    timeout(WAIT, blocked).await.unwrap().unwrap();
    drop(peer);
    timeout(WAIT, terminated.cancelled()).await.unwrap();
    let mut shutdown = Box::pin(gateway.registry.shutdown());
    assert!(futures_util::poll!(&mut shutdown).is_pending());
    release.send(()).unwrap();
    timeout(WAIT, shutdown).await.unwrap().unwrap();
    gateway.end().await;
}

#[tokio::test]
async fn compressed_fragments_use_decompressed_message_bytes_and_allow_control_frames() {
    use flate2::{Compress, Compression, FlushCompress};
    use tokio::io::AsyncWriteExt as _;
    use tokio_tungstenite::tungstenite::protocol::frame::{
        FrameHeader,
        coding::{Data, OpCode},
    };

    let (posted, mut posts) = mpsc::unbounded_channel();
    let gateway = Harness::start(
        Limits::default(),
        Some(Arc::new(Sessions { posted, gate: None })),
        None,
    )
    .await;
    let request = || {
        let mut request = format!("ws://{}/ws", gateway.address)
            .into_client_request()
            .unwrap();
        request.headers_mut().insert(
            "sec-websocket-extensions",
            "permessage-deflate; client_max_window_bits; client_no_context_takeover"
                .parse()
                .unwrap(),
        );
        request
    };
    let (mut peer, response) = connect_async(request()).await.unwrap();
    assert_eq!(
        response.headers()["sec-websocket-extensions"],
        "permessage-deflate; client_no_context_takeover; server_max_window_bits=12; client_max_window_bits=12"
    );
    assert_eq!(value(&mut peer).await["type"], "connected");

    for extra in [0, 1] {
        let mut compressor = Compress::new(Compression::fast(), false);
        let prefix = r#"{"session_id":"s1","content":""#;
        let suffix = "\"}";
        let size = wire::HARD_FRAME_BYTES + extra;
        let text = format!(
            "{prefix}{}{suffix}",
            "x".repeat(size - prefix.len() - suffix.len())
        );
        let (head, tail) = text.as_bytes().split_at(size / 2);
        for (opcode, chunk, fin) in [(Data::Text, head, false), (Data::Continue, tail, true)] {
            let mut compressed = Vec::with_capacity(chunk.len());
            compressor
                .compress_vec(chunk, &mut compressed, FlushCompress::Sync)
                .unwrap();
            if fin {
                assert!(compressed.ends_with(&[0, 0, 0xff, 0xff]));
                compressed.truncate(compressed.len() - 4);
            }
            let header = FrameHeader {
                is_final: fin,
                rsv1: !fin,
                opcode: OpCode::Data(opcode),
                mask: Some([0; 4]),
                ..FrameHeader::default()
            };
            let mut wire = Vec::new();
            header.format(compressed.len() as u64, &mut wire).unwrap();
            let MaybeTlsStream::Plain(socket) = peer.get_mut() else {
                unreachable!()
            };
            socket.write_all(&wire[..1]).await.unwrap();
            socket.write_all(&wire[1..]).await.unwrap();
            for part in compressed.chunks(4096) {
                socket.write_all(part).await.unwrap();
            }
            if !fin {
                peer.send(Message::Ping(vec![8].into())).await.unwrap();
                assert_eq!(next(&mut peer).await, Message::Pong(vec![8].into()));
            }
        }
        if extra == 0 {
            let event = timeout(WAIT, posts.recv()).await.unwrap().unwrap();
            assert_eq!(event.content.len(), size - prefix.len() - suffix.len());
        } else {
            assert!(
                matches!(next(&mut peer).await, Message::Close(Some(close)) if u16::from(close.code) == 1009)
            );
            assert!(posts.try_recv().is_err());
        }
    }
    let (mut healthy, _) = gateway.peer("", "user").await;
    send(
        &mut healthy,
        json!({"session_id":"s1","content":"independent"}),
    )
    .await;
    assert_eq!(
        timeout(WAIT, posts.recv()).await.unwrap().unwrap().content,
        "independent"
    );
    gateway.end().await;
}

#[tokio::test]
async fn a_compression_error_closes_only_the_offending_connection() {
    use tokio::io::AsyncWriteExt as _;

    let gateway = Harness::start(Limits::default(), None, None).await;
    let mut request = format!("ws://{}/ws", gateway.address)
        .into_client_request()
        .unwrap();
    request.headers_mut().insert(
        "sec-websocket-extensions",
        "permessage-deflate".parse().unwrap(),
    );
    let (mut peer, _) = connect_async(request.clone()).await.unwrap();
    assert_eq!(value(&mut peer).await["type"], "connected");
    let MaybeTlsStream::Plain(socket) = peer.get_mut() else {
        unreachable!()
    };
    socket
        .write_all(&[0xc1, 0x81, 0, 0, 0, 0, 0xff])
        .await
        .unwrap();
    assert!(
        matches!(next(&mut peer).await, Message::Close(Some(close)) if u16::from(close.code) == 1002)
    );
    let (mut unmasked, _) = connect_async(request).await.unwrap();
    assert_eq!(value(&mut unmasked).await["type"], "connected");
    let MaybeTlsStream::Plain(socket) = unmasked.get_mut() else {
        unreachable!()
    };
    socket.write_all(&[0x81, 0x01, b'x']).await.unwrap();
    assert!(
        matches!(next(&mut unmasked).await, Message::Close(Some(close)) if u16::from(close.code) == 1002)
    );
    let (mut healthy, _) = gateway.peer("", "user").await;
    healthy.send(Message::Ping(vec![42].into())).await.unwrap();
    assert_eq!(next(&mut healthy).await, Message::Pong(vec![42].into()));
    gateway.end().await;
}

#[tokio::test]
async fn shutdown_reclaims_a_compressed_frame_before_its_worker_starts() {
    use flate2::{Compress, Compression, FlushCompress};
    use tokio::io::AsyncWriteExt as _;
    use tokio_tungstenite::tungstenite::protocol::frame::{
        FrameHeader,
        coding::{Data, OpCode},
    };

    let (posted, mut posts) = mpsc::unbounded_channel();
    let gateway = Harness::start(
        Limits::default(),
        Some(Arc::new(Sessions { posted, gate: None })),
        None,
    )
    .await;
    let mut request = format!("ws://{}/ws", gateway.address)
        .into_client_request()
        .unwrap();
    request.headers_mut().insert(
        "sec-websocket-extensions",
        "permessage-deflate".parse().unwrap(),
    );
    let (mut peer, _) = connect_async(request).await.unwrap();
    assert_eq!(value(&mut peer).await["type"], "connected");
    let (entered, blocked) = tokio::sync::oneshot::channel();
    let (release, wait) = std::sync::mpsc::channel();
    *gateway
        .registry
        .connection_hooks
        .before_cpu_start
        .lock()
        .unwrap() = Some(Box::new(move || {
        entered.send(()).unwrap();
        let _ = wait.recv();
    }));
    let text = json!({"session_id":"s1","content":"x".repeat(64 * 1024)}).to_string();
    let mut compressed = Vec::with_capacity(text.len());
    Compress::new(Compression::fast(), false)
        .compress_vec(text.as_bytes(), &mut compressed, FlushCompress::Sync)
        .unwrap();
    assert!(compressed.ends_with(&[0, 0, 0xff, 0xff]));
    compressed.truncate(compressed.len() - 4);
    let mut wire = Vec::new();
    FrameHeader {
        rsv1: true,
        opcode: OpCode::Data(Data::Text),
        mask: Some([0; 4]),
        ..FrameHeader::default()
    }
    .format(compressed.len() as u64, &mut wire)
    .unwrap();
    wire.extend_from_slice(&compressed);
    let MaybeTlsStream::Plain(socket) = peer.get_mut() else {
        unreachable!()
    };
    socket.write_all(&wire).await.unwrap();
    timeout(WAIT, blocked).await.unwrap().unwrap();
    gateway.stop.cancel();
    assert!(
        matches!(next(&mut peer).await, Message::Close(Some(close)) if u16::from(close.code) == 1001)
    );
    gateway.end().await;
    assert!(posts.try_recv().is_err());
    release.send(()).unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn reset_during_a_compressed_frame_frees_the_tcp_identity() {
    use tokio::io::AsyncWriteExt as _;

    let gateway = Harness::start(Limits::default(), None, None).await;
    let mut request = format!("ws://{}/ws?client_id=compressed-reset", gateway.address)
        .into_client_request()
        .unwrap();
    request.headers_mut().insert(
        "sec-websocket-extensions",
        "permessage-deflate".parse().unwrap(),
    );
    let (mut peer, _) = connect_async(request).await.unwrap();
    assert_eq!(value(&mut peer).await["type"], "connected");
    let original = gateway.registry.lookup("compressed-reset").unwrap();
    let released = gateway.registry.termination(&original.key).unwrap();
    let MaybeTlsStream::Plain(socket) = peer.get_mut() else {
        unreachable!()
    };
    socket
        .write_all(&[0xc1, 0xc0, 0, 0, 0, 0, 0x02])
        .await
        .unwrap();
    socket.set_zero_linger().unwrap();
    drop(peer);
    timeout(WAIT, released.cancelled()).await.unwrap();
    let (mut replacement, _) = gateway.peer("?client_id=compressed-reset", "user").await;
    assert_ne!(
        gateway.registry.lookup("compressed-reset").unwrap().key,
        original.key
    );
    replacement
        .send(Message::Ping(vec![31].into()))
        .await
        .unwrap();
    assert_eq!(next(&mut replacement).await, Message::Pong(vec![31].into()));
    gateway.end().await;
}
