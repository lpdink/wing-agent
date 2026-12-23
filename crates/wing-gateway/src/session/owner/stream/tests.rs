use futures_util::StreamExt;
use serde_json::json;

use super::*;
use crate::session::owner::{live::event, metadata::object};

#[tokio::test]
async fn session_stream_allows_one_frameable_large_event_but_limits_backlog() {
    let hub = Hub::<Delivery, ()>::default();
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
        hub.publish(
            Delivery::Event(value),
            |_| panic!("live events have measured charge"),
            |_| true,
        );
    };
    publish("delivered", String::new());
    publish("text", "\0".repeat(3 * 1024 * 1024));
    for expected in ["delivered", "text"] {
        let Delivery::Event(event) = quick.next().await.unwrap().unwrap() else {
            panic!("expected live event");
        };
        assert_eq!(event.kind, expected);
    }
    publish("text", "\0".repeat(3 * 1024 * 1024));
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
