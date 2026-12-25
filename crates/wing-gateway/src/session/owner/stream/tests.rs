use futures_util::StreamExt;
use serde_json::json;

use super::*;
use crate::session::owner::{live::event, metadata::object};

#[tokio::test]
async fn session_stream_keeps_large_events_and_more_than_256_subscriptions() {
    let hub = Hub::<Publication, ()>::default();
    let mut last = hub.subscribe((), CancellationToken::new()).unwrap();
    let mut paused = hub.subscribe((), CancellationToken::new()).unwrap();
    let publish = |kind, text: &str| {
        let value = event(
            "sid",
            "request",
            kind,
            object(json!({"content":text})),
            false,
        );
        hub.publish(Publication::measure(value), |_| true);
    };
    let body = "x".repeat(16 * 1024 * 1024);
    publish("delivered", "");
    publish("text", &body);
    assert_eq!(next_event(&mut last).await.kind, "delivered");
    assert!(next_event(&mut last).await.fields["content"].as_str() == Some(&body));
    publish("text", &body);
    publish("done", "tail");
    assert!(next_event(&mut last).await.fields["content"].as_str() == Some(&body));
    assert_eq!(next_event(&mut last).await.fields["content"], "tail");
    assert_eq!(next_event(&mut paused).await.kind, "delivered");
    for _ in 0..2 {
        assert!(next_event(&mut paused).await.fields["content"].as_str() == Some(&body));
    }
    assert_eq!(next_event(&mut paused).await.fields["content"], "tail");
    let mut watchers: Vec<_> = (0..257)
        .map(|_| hub.subscribe((), CancellationToken::new()).unwrap())
        .collect();
    publish("done", "all");
    for watcher in &mut watchers {
        assert_eq!(next_event(watcher).await.fields["content"], "all");
    }
    hub.close();
    for watcher in &mut watchers {
        assert!(watcher.next().await.is_none());
    }
    assert_eq!(
        hub.subscribe((), CancellationToken::new())
            .err()
            .unwrap()
            .kind,
        ErrorKind::Unavailable
    );
}

#[tokio::test]
async fn internal_stream_finishes_after_delivering_an_event_above_the_old_resident_cap() {
    let hub = Hub::<Publication, ()>::default();
    let mut watch = hub.subscribe((), CancellationToken::new()).unwrap();
    let len = 97 * 1024 * 1024;
    let content = "x".repeat(len) + "tail";
    let fields = [("content".into(), serde_json::Value::String(content))]
        .into_iter()
        .collect();
    hub.publish(
        Publication::measure(event("sid", "request", "text", fields, false)),
        |_| true,
    );
    hub.finish();
    let last = next_event(&mut watch).await;
    let body = last.fields["content"].as_str().unwrap();
    assert_eq!(body.len(), len + 4);
    assert!(body.as_bytes()[..len].iter().all(|byte| *byte == b'x'));
    assert_eq!(&body[len..], "tail");
    assert!(watch.next().await.is_none());
    assert_eq!(
        hub.subscribe((), CancellationToken::new())
            .err()
            .unwrap()
            .kind,
        ErrorKind::Unavailable
    );
}

#[tokio::test]
async fn list_stream_keeps_order_per_filter_and_reports_explicit_retirement() {
    let hub = Hub::<SessionListChange, bool>::default();
    let mut quick = hub.subscribe(true, CancellationToken::new()).unwrap();
    let mut second = hub.subscribe(true, CancellationToken::new()).unwrap();
    let mut uninterested = hub.subscribe(false, CancellationToken::new()).unwrap();
    hub.publish(SessionListChange::Changed("one".into()), |filter| *filter);
    hub.publish(SessionListChange::Reset, |filter| *filter);
    for stream in [&mut quick, &mut second] {
        assert!(
            matches!(stream.next().await.unwrap().unwrap(), SessionListChange::Changed(id) if id == "one")
        );
        assert!(matches!(
            stream.next().await.unwrap().unwrap(),
            SessionListChange::Reset
        ));
    }
    assert!(futures_util::poll!(uninterested.next()).is_pending());
    hub.fail_matching(ErrorKind::HistoryChanged, "history cut changed", |filter| {
        *filter
    });
    for stream in [&mut quick, &mut second] {
        let failure = stream.next().await.unwrap().err().unwrap();
        assert_eq!(failure.kind, ErrorKind::HistoryChanged);
        assert_eq!(failure.detail, "history cut changed");
        assert!(stream.next().await.is_none());
    }
    hub.publish(SessionListChange::Reset, |_| true);
    assert!(matches!(
        uninterested.next().await.unwrap().unwrap(),
        SessionListChange::Reset
    ));
}

#[tokio::test]
async fn blocking_copy_enters_while_two_previous_copies_are_held() {
    let mut held = Vec::new();
    for _ in 0..3 {
        let (started, entered) = tokio::sync::oneshot::channel();
        let (release, wait) = std::sync::mpsc::channel();
        let job = tokio::spawn(copy(move || {
            started.send(()).unwrap();
            wait.recv_timeout(std::time::Duration::from_secs(8))
                .unwrap()
        }));
        tokio::time::timeout(std::time::Duration::from_secs(3), entered)
            .await
            .unwrap()
            .unwrap();
        held.push((release, job));
    }
    for (n, (release, job)) in held.into_iter().enumerate() {
        release.send(n).unwrap();
        assert_eq!(job.await.unwrap().unwrap(), n);
    }
}

use crate::boundary::event::{Audience, Connection, ConnectionKey, EventSink, EventSubscription};
use tokio::sync::oneshot;

#[tokio::test]
async fn superseded_activation_leaves_the_live_member_registered() {
    let hub = Hub::<Publication, Filter>::default();
    let order = Arc::<SocketOrder>::default();
    let registry = Arc::new(Receipts::default());
    let key = ConnectionKey {
        client_id: "peer".into(),
        instance: uuid::Uuid::new_v4(),
    };
    let subscribe = |generation, replay, cancel| {
        let socket = SocketFilter::new(key.clone());
        let route = crate::session::http::SOCKET_REBIND
            .sync_scope((generation, replay, false), || {
                Route::new(key.clone(), order.clone(), registry.clone())
            });
        let feed = hub
            .subscribe_selected(
                Filter {
                    client_id: key.client_id.clone(),
                    kinds: None,
                    socket: Some(socket.clone()),
                },
                cancel,
                Some(route),
            )
            .unwrap();
        (socket, feed)
    };
    let (live, mut feed) = subscribe(1, false, CancellationToken::new());
    assert!(
        hub.activate_socket(&live, ReplayEligibility::default())
            .0
            .is_some()
    );
    let replaced = CancellationToken::new();
    let (older, _older_feed) = subscribe(2, true, replaced.clone());
    let newer = CancellationToken::new();
    let (_, newer_feed) = subscribe(3, true, newer.clone());
    assert!(replaced.is_cancelled());
    assert!(
        hub.activate_socket(&older, ReplayEligibility::default())
            .0
            .is_none()
    );
    newer.cancel();
    drop(newer_feed);
    hub.publish(
        Publication::measure(event(
            "sid",
            "r",
            "text",
            object(json!({"content":"continues"})),
            false,
        )),
        |_| true,
    );
    let (Delivery::Event(value), turn, _, _) = feed.next().await.unwrap().unwrap() else {
        panic!("expected the old live publication");
    };
    assert_eq!(value.fields["content"], "continues");
    turn.unwrap().ready().await;
}

#[test]
fn an_unresolved_old_refresh_cannot_reserve_a_second_copy_during_handoff() {
    let key = ConnectionKey {
        client_id: "peer".into(),
        instance: uuid::Uuid::new_v4(),
    };
    let mut route = Route::new(key, Arc::default(), Arc::new(Receipts::default()));
    let refresh = route.eligibility.refresh();
    let raw = Arc::new(Publication::measure(event(
        "sid",
        "r",
        "diff_content",
        object(json!({})),
        true,
    )));
    let mut early = LiveAdmissions::default();
    let payload = early.prepare(&mut route, &CancellationToken::new(), &raw, true);
    assert!(!early.needs_encoding());
    assert!(payload.admission.is_none());
    assert!(Arc::ptr_eq(&raw, &payload.value));
    let state = refresh.state.lock().unwrap();
    assert!(matches!(&*state, Err(observations) if observations.is_empty()));
}

type Receipt = (Vec<ConnectionKey>, oneshot::Sender<Result<()>>);

#[derive(Default)]
struct Receipts(Mutex<Vec<Receipt>>);

impl EventSink for Receipts {
    fn publish(&self, _: Audience, _: Event) -> Result<()> {
        unreachable!()
    }
}

impl ConnectionRegistry for Receipts {
    fn lookup(&self, _: &str) -> Result<Connection> {
        unreachable!()
    }
    fn authorize_list(&self, _: &str, _: &str) -> Result<Connection> {
        unreachable!()
    }
    fn bind_session(&self, _: &ConnectionKey, _: EventSubscription) -> Result<()> {
        unreachable!()
    }
    fn unbind_session(&self, _: &ConnectionKey, _: &str) {
        unreachable!()
    }
    fn bind_list(
        &self,
        _: &ConnectionKey,
        _: u64,
        _: ResultStream<crate::boundary::Document>,
    ) -> Result<()> {
        unreachable!()
    }
    fn unbind_list(&self, _: &ConnectionKey, _: u64) {
        unreachable!()
    }
    fn fence_delivery(
        &self,
        event: &mut Event,
        keys: &[ConnectionKey],
        _: Instant,
    ) -> Result<DeliveryFence> {
        let mut receipts = self.0.lock().unwrap();
        let (sent, received) = oneshot::channel();
        event
            .fields
            .insert(DELIVERY_FENCE.into(), receipts.len().to_string().into());
        receipts.push((keys.to_vec(), sent));
        Ok(Box::pin(async { received.await.unwrap() }))
    }
}

fn socket(id: &str) -> SocketFilter {
    SocketFilter::new(ConnectionKey {
        client_id: id.into(),
        instance: uuid::Uuid::new_v4(),
    })
}

fn watch(
    hub: &Hub<Publication, Filter>,
    socket: Option<SocketFilter>,
    cancel: CancellationToken,
    kind: Option<&str>,
) -> ResultStream<Delivery> {
    hub.subscribe(
        Filter {
            client_id: socket
                .as_ref()
                .map_or("direct", |socket| socket.key.client_id.as_str())
                .into(),
            socket,
            kinds: kind.map(|kind| [kind.into()].into_iter().collect()),
        },
        cancel,
    )
    .unwrap()
}

fn terminal(hub: &Hub<Publication, Filter>, registry: &Receipts) -> Option<DeliveryFence> {
    let one = event(
        "sid",
        "same-rid",
        "aside_done",
        object(json!({"content":"answer"})),
        false,
    );
    hub.publish_aside(one, true, Some(registry), |filter| {
        filter
            .kinds
            .as_ref()
            .is_none_or(|kinds| kinds.contains("aside_done"))
    })
    .0
    .unwrap()
}

async fn next_event(stream: &mut ResultStream<Delivery>) -> Event {
    let Delivery::Event(event) = stream.next().await.unwrap().unwrap() else {
        panic!("expected ordinary event");
    };
    event
}

#[tokio::test]
async fn aside_fence_selects_only_admitted_active_socket_generation() {
    let hub = Hub::default();
    let registry = Receipts::default();
    let key = socket("client");
    let mut staged = watch(&hub, Some(key.clone()), CancellationToken::new(), None);
    let mut internal = watch(&hub, None, CancellationToken::new(), None);
    let observer = socket("filtered");
    let mut filtered = watch(
        &hub,
        Some(observer.clone()),
        CancellationToken::new(),
        Some("text"),
    );
    hub.activate_socket(&observer, Default::default());
    assert!(terminal(&hub, &registry).is_none());
    assert!(registry.0.lock().unwrap().is_empty());
    assert!(
        !next_event(&mut staged)
            .await
            .fields
            .contains_key(DELIVERY_FENCE)
    );
    assert!(
        !next_event(&mut internal)
            .await
            .fields
            .contains_key(DELIVERY_FENCE)
    );
    assert!(futures_util::poll!(filtered.next()).is_pending());

    let replacement = SocketFilter::new(key.key.clone());
    let cancel = CancellationToken::new();
    let mut active = watch(&hub, Some(replacement.clone()), cancel.clone(), None);
    let full = socket("full");
    let mut delayed = watch(&hub, Some(full.clone()), CancellationToken::new(), None);
    hub.activate_socket(&key, Default::default());
    hub.activate_socket(&replacement, Default::default());
    hub.activate_socket(&full, Default::default());
    for index in 0..130 {
        hub.publish(
            Publication::measure(event(
                "sid",
                "same-rid",
                "text",
                object(json!({"index": index})),
                false,
            )),
            |filter| filter.client_id == "full",
        );
    }
    let mut first = terminal(&hub, &registry).unwrap();
    let mut second = terminal(&hub, &registry).unwrap();
    for index in 0..130 {
        assert_eq!(next_event(&mut delayed).await.fields["index"], index);
    }
    assert_eq!(next_event(&mut delayed).await.fields[DELIVERY_FENCE], "0");
    assert_eq!(next_event(&mut delayed).await.fields[DELIVERY_FENCE], "1");
    assert_eq!(next_event(&mut active).await.fields[DELIVERY_FENCE], "0");
    assert_eq!(next_event(&mut active).await.fields[DELIVERY_FENCE], "1");
    assert!(
        !next_event(&mut internal)
            .await
            .fields
            .contains_key(DELIVERY_FENCE)
    );
    assert!(
        !next_event(&mut staged)
            .await
            .fields
            .contains_key(DELIVERY_FENCE)
    );
    assert!(futures_util::poll!(&mut first).is_pending());
    let receipts = std::mem::take(&mut *registry.0.lock().unwrap());
    let [(keys1, sent1), (keys2, sent2)] = <[_; 2]>::try_from(receipts).unwrap();
    for keys in [keys1, keys2] {
        assert_eq!(keys.len(), 2);
        assert!(keys.contains(&key.key));
        assert!(keys.contains(&full.key));
    }
    sent2.send(Ok(())).unwrap();
    assert!(futures_util::poll!(&mut first).is_pending());
    (&mut second).await.unwrap();
    cancel.cancel();
    assert_eq!(first.await.unwrap_err().kind, ErrorKind::Unavailable);
    assert!(sent1.is_closed());
    drop(delayed);
    assert!(terminal(&hub, &registry).is_none());
}

#[tokio::test]
async fn ordinary_bus_terminal_does_not_abandon_an_admission_receiver() {
    use crate::boundary::Shutdown;
    use crate::session::owner::tests::Fixture;

    let fixture = Fixture::new();
    let owner = fixture.sessions();
    let sid = "dream-terminal";
    fixture.create(&owner, sid).await;
    let bus = &owner.core.live(sid).unwrap().bus;
    let binding = socket("observer");
    let registry = Arc::new(Receipts::default());
    let order = Arc::new(SocketOrder::default());
    let mut stream = bus
        .subscribers
        .subscribe_selected(
            Filter {
                client_id: binding.key.client_id.clone(),
                kinds: None,
                socket: Some(binding.clone()),
            },
            CancellationToken::new(),
            Some(Route::new(binding.key.clone(), order, registry.clone())),
        )
        .unwrap();
    drop(
        bus.subscribers
            .activate_socket(&binding, Default::default()),
    );
    for kind in ["aside_started", "aside_done", "notice"] {
        bus.publish(
            Audience::Session,
            event(
                sid,
                "background-result",
                kind,
                object(json!({"purpose":"dream"})),
                false,
            ),
        )
        .unwrap();
    }
    for expected in ["aside_started", "aside_done", "notice"] {
        let (Delivery::Event(event), turn, admission, _) = stream.next().await.unwrap().unwrap()
        else {
            panic!("expected a live event");
        };
        assert_eq!(event.kind, expected);
        assert!(admission.is_none());
        turn.unwrap().ready().await;
    }
    assert!(registry.0.lock().unwrap().is_empty());
    owner.shutdown().await.unwrap();
}

#[tokio::test]
async fn aside_transport_receipt_failure_preserves_the_completed_answer() {
    use crate::boundary::Shutdown;

    let f = super::super::tests::Fixture::new();
    let owner = f.sessions();
    f.create(&owner, "aside-receipt").await;
    let bus = &owner.core.live("aside-receipt").unwrap().bus;
    let registry = Arc::new(Receipts::default());
    let binding = socket("watch");
    let mut stream = watch(
        &bus.subscribers,
        Some(binding.clone()),
        CancellationToken::new(),
        None,
    );
    bus.subscribers
        .activate_socket(&binding, Default::default());
    let events = crate::session::owner::live::AsideEvents::new(bus.clone(), Some(registry.clone()));
    for (id, kind) in [
        ("disconnected", ErrorKind::Unavailable),
        ("timeout", ErrorKind::TimedOut),
    ] {
        events
            .publish(
                Audience::Session,
                event(
                    "aside-receipt",
                    id,
                    "aside_done",
                    object(json!({"content":"complete answer"})),
                    false,
                ),
            )
            .unwrap();
        let terminal = next_event(&mut stream).await;
        assert_eq!(terminal.request_id, id);
        assert_eq!(terminal.fields["content"], "complete answer");
        let (keys, sent) = registry.0.lock().unwrap().pop().unwrap();
        assert_eq!(keys.as_slice(), std::slice::from_ref(&binding.key));
        sent.send(Err(error(kind, "test observer transport failed")))
            .unwrap();
        events.take_terminal().fence.unwrap().await.unwrap();
    }
    owner.shutdown().await.unwrap();
}

#[tokio::test]
async fn aside_releases_request_ownership_before_the_writer_settles() {
    use crate::boundary::Shutdown;
    use crate::session::api::SessionHttp;
    use crate::session::owner::tests::{Fixture, bounded, context};

    let f = Fixture::new();
    f.emit_aside_done();
    let owner = f.sessions();
    let id = "aside-held-write";
    f.create(&owner, id).await;
    let live = owner.core.live(id).unwrap();
    let registry = Arc::new(Receipts::default());
    let binding = socket("slow");
    let cancel = CancellationToken::new();
    let mut stream = watch(
        &live.bus.subscribers,
        Some(binding.clone()),
        cancel.child_token(),
        None,
    );
    live.bus
        .subscribers
        .activate_socket(&binding, Default::default());
    let request = || {
        owner.aside_socket(
            context(id, "same-rid"),
            "complete".into(),
            cancel.clone(),
            registry.clone(),
        )
    };
    let reply = request();
    tokio::pin!(reply);
    assert!(futures_util::poll!(&mut reply).is_pending());
    let first = bounded(next_event(&mut stream)).await;
    assert_eq!(first.request_id, "same-rid");
    assert_eq!(first.fields["content"], "complete");
    let (_, first_receipt) = registry.0.lock().unwrap().remove(0);
    assert!(!first_receipt.is_closed());
    assert_eq!(bounded(&mut reply).await.unwrap()["content"], "complete");
    assert!(!first_receipt.is_closed());
    assert_eq!(bounded(request()).await.unwrap()["request_id"], "same-rid");
    assert!(!first_receipt.is_closed());
    let next = next_event(&mut stream).await;
    assert_eq!(next.request_id, "same-rid");
    let (_, next_receipt) = registry.0.lock().unwrap().remove(0);
    first_receipt
        .send(Err(error(ErrorKind::Unavailable, "observer left")))
        .unwrap();
    next_receipt.send(Ok(())).unwrap();
    owner.shutdown().await.unwrap();
}
