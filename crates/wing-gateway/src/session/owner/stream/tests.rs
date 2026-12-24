use futures_util::StreamExt;
use serde_json::json;

use super::*;
use crate::session::owner::{live::event, metadata::object};

#[tokio::test]
async fn session_stream_allows_one_frameable_large_event_but_limits_backlog() {
    let hub = Hub::<Publication, ()>::default();
    let mut quick = hub.subscribe((), CancellationToken::new()).unwrap();
    let mut paused = hub.subscribe((), CancellationToken::new()).unwrap();
    let publish = |kind, text: String| {
        let value = event(
            "sid",
            "request",
            kind,
            object(json!({"content":text})),
            false,
        );
        hub.publish(Publication::measure(value), Publication::size, |_| true);
    };
    publish("delivered", String::new());
    publish("text", "x".repeat(QUEUE_BYTES));
    for expected in ["delivered", "text"] {
        let Delivery::Event(event) = quick.next().await.unwrap().unwrap() else {
            panic!("expected live event");
        };
        assert_eq!(event.kind, expected);
    }
    publish("text", "x".repeat(QUEUE_BYTES));
    assert_eq!(
        paused.next().await.unwrap().err().unwrap().kind,
        ErrorKind::Lagged
    );
    assert!(paused.next().await.is_none());
    assert!(quick.next().await.unwrap().is_ok());
    let budget = Budget::default();
    assert!(budget.reserve(LARGE_EVENT_BYTES + 1).is_none());
    assert!(matches!(
        budget.reserve(QUEUE_BYTES),
        Some(Charge::Queued(_))
    ));
    assert!(budget.reserve(1).is_none());
    assert!(matches!(
        budget.reserve(LARGE_EVENT_BYTES),
        Some(Charge::Large)
    ));
}

#[tokio::test]
async fn session_stream_skips_unobserved_work_and_keeps_order_across_shared_copies() {
    let hub = Hub::<SessionListChange, bool>::default();
    let mut quick = hub.subscribe(true, CancellationToken::new()).unwrap();
    let mut second = hub.subscribe(true, CancellationToken::new()).unwrap();
    let _uninterested = hub.subscribe(false, CancellationToken::new()).unwrap();
    assert_eq!(
        hub.publish(
            SessionListChange::Reset,
            |_| panic!("no recipient"),
            |_| false
        ),
        0
    );
    let id = "x".repeat(INLINE_CLONE_BYTES * 2);
    assert_eq!(
        hub.publish(
            SessionListChange::Changed(id.clone()),
            |_| id.len(),
            |filter| *filter
        ),
        0
    );
    assert_eq!(
        hub.publish(SessionListChange::Reset, |_| 0, |filter| *filter),
        0
    );
    for stream in [&mut quick, &mut second] {
        assert!(
            matches!(stream.next().await.unwrap().unwrap(), SessionListChange::Changed(received) if received == id)
        );
        assert!(matches!(
            stream.next().await.unwrap().unwrap(),
            SessionListChange::Reset
        ));
    }
}

use crate::boundary::event::{Audience, Connection, ConnectionKey, EventSink, EventSubscription};
use tokio::sync::oneshot;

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

fn terminal(hub: &Hub<Publication, Filter>, registry: &Receipts) -> (u64, Option<DeliveryFence>) {
    let one = event(
        "sid",
        "same-rid",
        "aside_done",
        object(json!({"content":"answer"})),
        false,
    );
    let (rejected, fence) = hub.publish_aside(one, 1024, registry, |filter| {
        filter
            .kinds
            .as_ref()
            .is_none_or(|kinds| kinds.contains("aside_done"))
    });
    (rejected, fence.unwrap())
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
    hub.activate_socket(&observer);
    assert!(terminal(&hub, &registry).1.is_none());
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
    let mut lagged = watch(&hub, Some(full.clone()), CancellationToken::new(), None);
    hub.activate_socket(&key);
    hub.activate_socket(&replacement);
    hub.activate_socket(&full);
    for _ in 0..QUEUE_ITEMS {
        hub.publish(
            Publication::measure(event("sid", "same-rid", "text", Default::default(), false)),
            Publication::size,
            |filter| filter.client_id == "full",
        );
    }
    let (rejected, first) = terminal(&hub, &registry);
    assert_eq!(rejected, 1);
    let mut first = first.unwrap();
    let mut second = terminal(&hub, &registry).1.unwrap();
    assert_eq!(
        lagged.next().await.unwrap().err().unwrap().kind,
        ErrorKind::Lagged
    );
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
    assert_eq!(keys1.as_slice(), std::slice::from_ref(&key.key));
    assert_eq!(keys2, [key.key]);
    sent2.send(Ok(())).unwrap();
    assert!(futures_util::poll!(&mut first).is_pending());
    (&mut second).await.unwrap();
    cancel.cancel();
    assert_eq!(first.await.unwrap_err().kind, ErrorKind::Unavailable);
    assert!(sent1.is_closed());
    assert!(terminal(&hub, &registry).1.is_none());
}
