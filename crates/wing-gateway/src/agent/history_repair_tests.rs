use super::*;
use crate::boundary::ResultStream;

#[test]
fn capacity_is_reserved_and_released_across_owners() {
    static LIMIT: budget::Budget = budget::Budget::new(100);
    let mut first = LIMIT.reserve(60).unwrap();
    let mut second = LIMIT.reserve(40).unwrap();
    assert!(first.resize(61).is_err());
    assert_eq!(first.size(), 60);
    second.release_to(10);
    first.resize(90).unwrap();
    assert!(LIMIT.reserve(1).is_err());
    drop(first);
    drop(second);
    assert!(LIMIT.reserve(100).is_ok());
}

#[tokio::test]
async fn ingest_slices_measure_nested_assistant_blocks_and_tool_arguments() {
    let nested = "界".repeat(410_000);
    let assistant =
        object(json!({"role": "assistant", "content_blocks": [{"type": "text", "text": nested}]}));
    let tool = object(json!({"role": "assistant", "content_blocks": [{
        "type": "tool_use", "id": "real-call", "name": "Write", "input": {"data": [nested]}
    }]}));
    let huge = object(json!({"role": "user", "content": "x".repeat(3 * 1024 * 1024)}));
    let tail = object(json!({"role": "event", "type": "done"}));
    let mut rows: ResultStream<Document> = Box::pin(futures_util::stream::iter(
        [assistant, tool, huge, tail].into_iter().map(Ok),
    ));
    let cancel = CancellationToken::new();
    let mut slices = IngestSlices::default();
    for min in [1_230_000, 1_230_000, 3 * 1024 * 1024, 0] {
        let segment = slices.next(&mut rows, &cancel).await.unwrap();
        assert_eq!(segment.len(), 1);
        assert!(segment[0].1 > min);
    }
    assert!(slices.next(&mut rows, &cancel).await.unwrap().is_empty());
}

#[tokio::test]
async fn confirmed_result_work_has_capacity_when_history_workers_are_occupied() {
    let (done_tx, done_rx) = std::sync::mpsc::channel();
    let bulk = budget::BULK.clone().acquire_many_owned(2).await.unwrap();
    let cancel = CancellationToken::new();
    let result = tokio::time::timeout(
        std::time::Duration::from_secs(3),
        compute(&CONFIRMATIONS, &cancel, move || {
            done_tx.send(42).unwrap();
            Ok(())
        }),
    )
    .await;
    drop(bulk);
    result.unwrap().unwrap();
    assert_eq!(done_rx.try_recv().unwrap(), 42);
}

#[test]
fn media_names_stay_explicit_on_live_events_and_optional_on_disk() {
    let item = MediaRef {
        id: "fixture".into(),
        mime: "image/png".into(),
        bytes: 42,
        width: 2,
        height: 3,
        name: None,
    };
    let live = media_value(std::slice::from_ref(&item), false);
    let disk = media_value(std::slice::from_ref(&item), true);
    assert_eq!(live[0].get("name"), Some(&Value::Null));
    assert_eq!(disk[0].get("name"), None);
    assert_eq!(
        serde_json::from_value::<Vec<MediaRef>>(disk).unwrap()[0].id,
        item.id
    );
}
