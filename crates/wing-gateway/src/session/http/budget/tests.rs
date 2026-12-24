use super::*;
use serde_json::json;

#[test]
fn session_replay_budget_checks_the_complete_escaped_ws_event() {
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
    let envelope = json!({
        "type": "sync_session", "created_at": "1970-01-01T00:00:00",
        "request_id": "rid", "session_id": "sid", "content": "",
    });
    let room = MAX_WS_EVENT_BYTES - serde_json::to_vec(&envelope).unwrap().len();
    let mut text = String::with_capacity(room / 6 + room % 6 + 1);
    text.extend(std::iter::repeat_n('\0', room / 6));
    text.extend(std::iter::repeat_n('x', room % 6));
    event.fields.insert("content".into(), text.into());
    assert!(check_replay_event(&event).is_ok());
    assert!(event_resident_bytes(&event, MAX_SNAPSHOT_BYTES).is_some());
    let Some(Value::String(mut text)) = event.fields.remove("content") else {
        panic!("expected a text body");
    };
    text.push('x');
    event.fields.insert("content".into(), text.into());
    assert!(check_replay_event(&event).is_err());
}
