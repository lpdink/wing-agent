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
    let frame = build_deltas(
        4,
        1,
        Delta {
            upsert: vec![row("a", &"界".repeat(30)), row("b", &"🌱".repeat(15))],
            remove: vec!["c".to_owned()],
            archive: true,
        },
        350,
    )
    .unwrap();
    assert_eq!(frame.len(), 2);
    assert_eq!(frame[0]["seq"], 2);
    assert_eq!(frame[1]["seq"], 3);
    assert_eq!(frame[0]["upsert"][0]["id"], "a");
    assert_eq!(frame[1]["upsert"][0]["id"], "b");
    assert_eq!(frame[1]["remove"], json!(["c"]));
    assert_eq!(frame[1]["archive_changed"], true);
    assert!(!frame[0].contains_key("archive_changed"));
    assert!(
        build_deltas(
            1,
            0,
            Delta {
                upsert: vec![row("a", &"🌱".repeat(100))],
                ..Delta::default()
            },
            350
        )
        .is_none()
    );
    let mut size = AsciiSize::default();
    serde_json::to_writer(&mut size, "\u{7f}\\\n🌱界").unwrap();
    assert_eq!(size.0, 2 + 6 + 2 + 2 + 12 + 6);
}

#[tokio::test]
async fn session_http_list_distinguishes_terminal_loss_and_no_visible_changes() {
    let mut ended: ResultStream<SessionListChange> = Box::pin(futures_util::stream::empty());
    assert!(next_batch(&mut ended).await.is_none());
    let mut after_notice: ResultStream<SessionListChange> = Box::pin(futures_util::stream::iter([
        Ok(SessionListChange::ArchiveChanged),
        Err(crate::boundary::GatewayError::new(
            ErrorKind::Lagged,
            "invalidation loss",
        )),
    ]));
    assert!(next_batch(&mut after_notice).await.is_none());
    let changes =
        (0..ROWS_PER_BATCH).map(|index| Ok(SessionListChange::Changed(format!("sid-{index}"))));
    let mut batch: ResultStream<SessionListChange> = Box::pin(futures_util::stream::iter(changes));
    let dirty = next_batch(&mut batch).await.unwrap();
    assert_eq!(dirty.ids.len(), ROWS_PER_BATCH);
    assert!(!dirty.archive);
}
