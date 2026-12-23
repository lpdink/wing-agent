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
