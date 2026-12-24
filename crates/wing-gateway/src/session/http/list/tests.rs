use super::*;

fn row(id: &str, text: &str) -> SessionListRow {
    SessionListRow {
        id: id.to_owned(),
        sort_time: 7.5,
        fields: Document::from_iter([("name".to_owned(), json!(text))]),
    }
}

#[test]
fn session_http_ascii_frame_bound_and_ordered_split() {
    let (frame, complete) = build_deltas(
        4,
        1,
        Delta {
            upsert: vec![row("a", &"界".repeat(30)), row("b", &"🌱".repeat(15))],
            remove: vec!["c".to_owned()],
            archive: true,
        },
        350,
    );
    assert!(complete);
    assert_eq!(frame.len(), 2);
    assert_eq!(frame[0]["seq"], 2);
    assert_eq!(frame[1]["seq"], 3);
    assert_eq!(frame[0]["upsert"][0]["id"], "a");
    assert_eq!(frame[1]["upsert"][0]["id"], "b");
    assert_eq!(frame[1]["remove"], json!(["c"]));
    assert_eq!(frame[1]["archive_changed"], true);
    assert!(!frame[0].contains_key("archive_changed"));
    let (frames, complete) = build_deltas(
        1,
        0,
        Delta {
            upsert: vec![row("valid", "small"), row("oversize", &"🌱".repeat(100))],
            ..Delta::default()
        },
        350,
    );
    assert!(!complete);
    assert_eq!(frames.len(), 1);
    assert_eq!(frames[0]["upsert"][0]["id"], "valid");
    let mut size = AsciiSize::default();
    serde_json::to_writer(&mut size, "\u{7f}\\\n🌱界").unwrap();
    assert_eq!(size.0, 2 + 6 + 2 + 2 + 12 + 6);
}

#[tokio::test]
async fn session_http_list_distinguishes_terminal_loss_and_no_visible_changes() {
    let mut ended: ResultStream<SessionListChange> = Box::pin(futures_util::stream::empty());
    assert!(
        next_batch(&mut ended, &mut Dirty::default())
            .await
            .is_none()
    );
    let mut after_notice: ResultStream<SessionListChange> = Box::pin(futures_util::stream::iter([
        Ok(SessionListChange::ArchiveChanged),
        Err(crate::boundary::GatewayError::new(
            ErrorKind::Lagged,
            "invalidation loss",
        )),
    ]));
    assert!(
        next_batch(&mut after_notice, &mut Dirty::default())
            .await
            .is_none()
    );
}

#[tokio::test]
async fn session_http_list_coalesces_duplicate_notices_and_drains_spillover_in_order() {
    use futures_util::FutureExt;

    let repeated = (0..65).map(|_| Ok(SessionListChange::Changed("sid-0".to_owned())));
    let unique =
        (1..=ROWS_PER_BATCH).map(|index| Ok(SessionListChange::Changed(format!("sid-{index}"))));
    let changes = repeated
        .chain(unique)
        .chain([Ok(SessionListChange::ArchiveChanged)]);
    let mut stream: ResultStream<SessionListChange> =
        Box::pin(futures_util::stream::iter(changes).chain(futures_util::stream::pending()));
    let mut pending = Dirty::default();
    let first = next_batch(&mut stream, &mut pending).await.unwrap();
    assert_eq!(
        first.ids,
        (0..ROWS_PER_BATCH)
            .map(|i| format!("sid-{i}"))
            .collect::<Vec<_>>()
    );
    assert!(first.archive);
    let second = next_batch(&mut stream, &mut pending)
        .now_or_never()
        .unwrap()
        .unwrap();
    assert_eq!(second.ids, ["sid-8"]);
    assert!(!second.archive);
}

#[tokio::test]
async fn session_http_list_collects_during_a_held_projection() {
    use futures_util::FutureExt;
    use tokio::sync::{mpsc, oneshot};

    let (send, receive) = mpsc::unbounded_channel();
    let mut changes: ResultStream<SessionListChange> = Box::pin(
        tokio_stream::wrappers::UnboundedReceiverStream::new(receive),
    );
    let (finish, projection) = oneshot::channel();
    let mut pending = Dirty::default();
    {
        let collect = collect_during(&mut changes, &mut pending, projection);
        tokio::pin!(collect);
        send.send(Ok(SessionListChange::Changed("new".to_owned())))
            .unwrap();
        send.send(Ok(SessionListChange::ArchiveChanged)).unwrap();
        assert!((&mut collect).now_or_never().is_none());
        finish.send(()).unwrap();
        collect.await.unwrap().unwrap();
    }
    let next = next_batch(&mut changes, &mut pending)
        .now_or_never()
        .unwrap()
        .unwrap();
    assert_eq!(next.ids, ["new"]);
    assert!(next.archive);
}
