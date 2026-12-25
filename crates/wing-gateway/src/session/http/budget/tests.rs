use super::*;

#[test]
fn large_fields_move_clone_to_the_worker_without_rejecting_the_event() {
    let mut event = Event {
        kind: "sync_session".into(),
        session_id: Some("sid".into()),
        request_id: "rid".into(),
        created_at: chrono::NaiveDateTime::default(),
        uuid: None,
        fields: crate::boundary::Document::from_iter([
            ("content".into(), Value::String(String::new())),
            ("discarded".into(), Value::Null),
            ("role".into(), "reserved".into()),
        ]),
    };
    let cap = 256 * 1024;
    assert!(
        event_resident_bytes_bounded(&event, cap, 128)
            .unwrap()
            .is_some()
    );
    event
        .fields
        .insert("content".into(), "\0".repeat(cap).into());
    assert_eq!(event_resident_bytes_bounded(&event, cap, 128), Ok(None));
    assert_eq!(event.fields["content"].as_str().unwrap().len(), cap);
}
