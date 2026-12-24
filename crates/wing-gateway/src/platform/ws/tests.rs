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
    queue::Budget,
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
    serde_json::from_str(next(peer).await.to_text().unwrap()).unwrap()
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
        ("overloaded", 503),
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
    let frames = encode(&error, 320, 1024, false).unwrap();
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
async fn no_recipient_does_not_project_and_queue_counters_include_inflight() {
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
    let budget = Budget::new(4, 1024);
    let mut inflight = budget.reserve(16).unwrap();
    inflight.resize(4, 1000).unwrap();
    assert!(budget.reserve(1).is_err());
    inflight.resize(1, 1000).unwrap();
    assert!(budget.reserve(25).is_err());
    let pending = budget.reserve(24).unwrap();
    assert!(inflight.resize(1, 1001).is_err());
    drop(pending);
    inflight.resize(1, 1024).unwrap();
    drop(inflight);
    assert!(budget.reserve(1024).is_ok());
    gateway.end().await;
}

#[test]
fn shared_budget_counts_pending_and_resized_frames_and_releases_each_lease() {
    let global = Budget::new(0, 100);
    let first = Budget::with_shared(2, 100, Some(global.clone()));
    let second = Budget::with_shared(2, 100, Some(global));
    let mut frame = first.reserve(20).unwrap();
    let other = second.reserve(70).unwrap();
    assert!(frame.resize(2, 31).is_err());
    assert!(second.reserve(11).is_err());
    frame.resize(1, 10).unwrap();
    let last = second.reserve(20).unwrap();
    drop((other, last));
    frame.resize(2, 100).unwrap();
    assert!(second.reserve(1).is_err());
    drop(frame);
    assert!(second.reserve(100).is_ok());
    let shared = super::queue::QueuedPayload::new(Payload::Event(record("text", None, "shared")));
    assert!(!shared.first_split(1));
    assert!(shared.first_split(2));
    assert!(!shared.clone().first_split(2));
}

#[tokio::test]
async fn recycling_initial_replay_returns_bad_request_in_the_same_http_exchange() {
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
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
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
    let drained = timeout(WAIT, async {
        while let Some(frame) = slow_peer.next().await {
            match frame {
                Ok(Message::Close(Some(close))) => {
                    assert_eq!(u16::from(close.code), 1013);
                    return;
                }
                Err(error) => panic!("slow socket closed before its close frame: {error}"),
                _ => {}
            }
        }
        panic!("missing 1013 close frame");
    })
    .await;
    assert!(drained.is_ok());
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
            arguments: arguments.as_object().unwrap().clone(),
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
    for _ in 0..Limits::default().outbound_slots - 2 {
        registry
            .publish(
                Audience::Client("slow".into()),
                record("text", None, "queued"),
            )
            .unwrap();
    }
    let error = registry
        .publish(
            Audience::Client("slow".into()),
            record("text", None, "overflow"),
        )
        .unwrap_err();
    assert_eq!(error.kind, ErrorKind::Overloaded);
    assert_eq!(registry.metrics().backlog_exceeded, 1);
    assert!(registry.lookup("slow").is_err());
    registry
        .publish(Audience::Global, record("text", None, "healthy"))
        .unwrap();
    assert_eq!(value(&mut healthy).await["content"], "healthy");
    loop {
        if let Message::Close(Some(close)) = next(&mut slow).await {
            assert_eq!(u16::from(close.code), 1013);
            assert_eq!(close.reason, "slow consumer");
            break;
        }
    }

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
async fn a_full_connection_replaces_existing_subscriptions_and_fences_future_list_generations() {
    let gateway = Harness::start(
        Limits {
            subscriptions: 1,
            ..Limits::default()
        },
        None,
        None,
    )
    .await;
    let (_peer, hello) = gateway.peer("", "user").await;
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
    assert_eq!(
        table
            .bind_session(
                &key,
                EventSubscription {
                    session_id: "s2".into(),
                    events: items().1
                }
            )
            .unwrap_err()
            .kind,
        ErrorKind::Overloaded
    );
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
async fn initial_batch_and_list_watermark_never_acknowledge_invalid_admission() {
    let registry = Arc::new(Registry::new(Limits {
        outbound_slots: 2,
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
        record("sync_session", None, "test"),
    ];
    assert_eq!(
        port.bind_session_with_initial(&key, subscription(), initial)
            .unwrap_err()
            .kind,
        ErrorKind::Conflict
    );
    assert!(channels.writes.try_recv().is_err());
    assert!(channels.streams.try_recv().unwrap().cancel.is_cancelled());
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
async fn production_bulk_saturation_preserves_live_and_tool_progress() {
    let hosts = Arc::new(Hosts::default());
    let gateway = Harness::start(Limits::default(), None, Some(hosts.clone())).await;
    let (mut healthy, _) = gateway.peer("?client_id=healthy", "user").await;
    let (mut host, _) = gateway.peer("?client_id=tool-1", "tool_runtime").await;
    let mut stopped = Vec::new();
    for index in 0..10 {
        let id = format!("stopped-{index}");
        let (peer, _) = gateway.peer(&format!("?client_id={id}"), "user").await;
        let mib = if index < 9 { 32 } else { 31 };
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
    let pressure = gateway.registry.output.bytes();
    assert!(pressure >= 319 * 1024 * 1024, "{pressure}");
    let (mut empty, _) = gateway.peer("?client_id=empty", "user").await;
    let (feed, events) = items();
    let connection = gateway.registry.lookup("empty").unwrap();
    let error = gateway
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
        .unwrap_err();
    assert!(super::queue::Pressure::process(&error));
    timeout(WAIT, feed.closed()).await.unwrap();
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
    assert!(gateway.registry.output.bytes() >= pressure);
    for (id, _) in &stopped {
        assert!(gateway.registry.lookup(id).is_ok());
    }
    let registry = gateway.registry.clone();
    gateway.end().await;
    assert_eq!(registry.output.bytes(), 0);
    assert_eq!(registry.input.bytes(), 0);
    println!(
        "stopped_tcp={} bulk_bytes={} healthy_three_frames_ms={control_ms:.3} end_to_tool_reply_ms={:.3} recycled=0 after_stop_out=0",
        stopped.len(),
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
async fn delivery_fences_are_scoped_bounded_and_cancellable() {
    let gateway = Harness::start(Limits::default(), None, None).await;
    let (_target, _) = gateway.peer("?client_id=target", "user").await;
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
    loop {
        match gateway.registry.fence_delivery(
            &mut event,
            std::slice::from_ref(&key),
            Instant::now() + WAIT,
        ) {
            Ok(fence) => held.push(fence),
            Err(error) => {
                assert_eq!(error.kind, ErrorKind::Overloaded);
                break;
            }
        }
    }
    assert_eq!(held.len(), 256);
    held.pop();
    let pending = gateway
        .registry
        .fence_delivery(&mut event, &[key], Instant::now() + WAIT)
        .unwrap();
    gateway.end().await;
    assert_eq!(pending.await.unwrap_err().kind, ErrorKind::Unavailable);
    drop(held);
}

#[tokio::test]
async fn process_overflow_retires_only_the_lagging_feed() {
    let gateway = Harness::start(
        Limits {
            global_outbound_bytes: 4 * 1024 * 1024,
            ..Limits::default()
        },
        None,
        None,
    )
    .await;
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
    send_a
        .send(Ok(record("text", Some("one"), "x".repeat(3 * 1024 * 1024))))
        .await
        .unwrap();
    let err = value(&mut peer).await;
    assert_eq!(err["status_code"], 503);
    assert_eq!(err["session_id"], "one");
    timeout(WAIT, send_a.closed()).await.unwrap();
    send_b.send(Ok(record("text", None, "kept"))).await.unwrap();
    assert_eq!(value(&mut peer).await["content"], "kept");
    let (list, frames) = items();
    gateway
        .registry
        .bind_list(&connection.key, 1, frames)
        .unwrap();
    let delta = json!({"type":"session_list_changed","generation":1,"seq":1,"upsert":["x".repeat(3 * 1024 * 1024)]});
    list.send(Ok(delta.as_object().unwrap().clone()))
        .await
        .unwrap();
    assert_eq!(
        value(&mut peer).await,
        json!({"type":"session_list_reset","generation":1,"seq":1})
    );
    timeout(WAIT, list.closed()).await.unwrap();
    let (list, frames) = items();
    gateway
        .registry
        .bind_list(&connection.key, 2, frames)
        .unwrap();
    let reset = json!({"type":"session_list_reset","generation":2,"seq":1});
    list.send(Ok(reset.as_object().unwrap().clone()))
        .await
        .unwrap();
    assert_eq!(value(&mut peer).await, reset);
    timeout(WAIT, list.closed()).await.unwrap();
    assert!(!connection.closed.is_cancelled());
    assert_eq!(gateway.registry.metrics().backlog_exceeded, 0);
    gateway.end().await;
}

#[tokio::test]
async fn reassembled_event_limit_is_distinct_from_connection_pressure() {
    let gateway = Harness::start(Limits::default(), None, None).await;
    let (mut peer, _) = gateway.peer("?client_id=too-large", "user").await;
    gateway
        .registry
        .publish(
            Audience::Client("too-large".into()),
            record(
                "sync_session",
                Some("s1"),
                "x".repeat(crate::boundary::event::WS_EVENT_BYTES),
            ),
        )
        .unwrap();
    let Message::Close(Some(close)) = next(&mut peer).await else {
        panic!("expected event limit close");
    };
    assert_eq!(u16::from(close.code), 1009);
    assert_eq!(close.reason, "WebSocket event exceeds transport limits");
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
    let ops =
        crate::services::ops::Ops::new(Arc::new(Config), storage.db, storage.usage_reads).unwrap();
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
