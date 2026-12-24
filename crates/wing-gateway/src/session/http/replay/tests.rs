use serde_json::json;

use super::*;

fn event(kind: &str, request: &str, fields: Value) -> Event {
    Event {
        kind: kind.into(),
        request_id: request.into(),
        session_id: Some("session".into()),
        created_at: chrono::DateTime::UNIX_EPOCH.naive_utc(),
        uuid: None,
        fields: fields.as_object().unwrap().clone(),
    }
}

#[test]
fn session_replay_pairs_only_confirmed_tail_messages_and_consumes_tool_ids_once() {
    let snapshot = event(
        "sync_session",
        "snapshot",
        json!({"messages":[
            {"role":"user","content":"last query"},
            {"role":"assistant","ts":"2026-01-01T00:00:00.012345"},
            {"role":"tool","tool_call_id":"A"}, {"role":"tool","tool_call_id":"B"}
        ]}),
    );
    let assistant = event(
        "assistant_turn",
        "turn",
        json!({"ts":"2026-01-01T00:00:00.012345"}),
    );
    let tool = |request, id| event("tool_result_turn", request, json!({"tool_use_id":id}));
    let mut cut = Cut::capture(&snapshot);
    assert!(!cut.observe(&tool("turn", "A")));
    assert!(cut.observe(&assistant));
    assert!(!cut.observe(&tool("unrelated", "A")));
    assert!(cut.observe(&tool("turn", "A")));
    assert!(!cut.observe(&tool("turn", "A")));
    assert!(cut.observe(&tool("turn", "B")));
    cut = Cut::capture(&snapshot);
    assert!(!cut.observe(&event("assistant_turn", "turn", json!({"ts":"new"}))));
    assert!(!cut.observe(&tool("turn", "A")));
    cut = Cut::capture(&snapshot);
    cut.observe(&event("turn_started", "turn", json!({})));
    assert!(!cut.observe(&assistant));
}

#[test]
fn session_replay_private_marker_leaves_the_public_filter_unchanged() {
    let kinds = BTreeSet::from(["tool_result_turn".to_owned()]);
    assert_eq!(
        with_pair_marker(false, Some(kinds.clone())),
        (Some(kinds.clone()), false)
    );
    let (internal, private) = with_pair_marker(true, Some(kinds));
    assert!(private);
    assert!(internal.unwrap().contains("assistant_turn"));
    assert_eq!(with_pair_marker(true, None), (None, false));
}

#[test]
fn session_replay_pairs_every_committed_tool_in_large_batches() {
    let mut messages = vec![json!({"role":"assistant","ts":"2026-01-01T00:00:00.012345"})];
    messages.extend((0..65).map(|i| json!({"role":"tool","tool_call_id":format!("tool-{i}")})));
    let snapshot = event(
        "session_history_refreshed",
        "snapshot",
        json!({"messages":messages}),
    );
    let mut cut = Cut::capture(&snapshot);
    let assistant = event(
        "assistant_turn",
        "turn",
        json!({"ts":"2026-01-01T00:00:00.012345"}),
    );
    assert!(cut.observe(&assistant));
    for i in 0..65 {
        let tool = event(
            "tool_result_turn",
            "turn",
            json!({"tool_use_id":format!("tool-{i}")}),
        );
        assert!(cut.observe(&tool));
        assert!(!cut.observe(&tool));
    }
}
