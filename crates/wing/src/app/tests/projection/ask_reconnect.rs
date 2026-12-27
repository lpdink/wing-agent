use crossterm::event::KeyCode;
use ratatui::style::Modifier;
use serde_json::{Value, json};

use super::*;
use crate::shared::panels::ask::ASK_CANCEL_CONTENT;

fn ask(call_id: &str, uuid: Option<&str>) -> Value {
    let mut ask = json!({
        "type": "ask",
        "created_at": "2026-01-01T00:00:00",
        "session_id": "test-session",
        "request_id": "fixture",
        "tool_call_id": call_id,
        "questions": [{"id": "notes", "header": "Notes", "question": "Any notes?"}]
    });
    if let Some(uuid) = uuid {
        ask["uuid"] = json!(uuid);
    }
    ask
}

fn settlement(ask: &Value, state: &str, answer: Option<&str>) -> Value {
    let mut event = ask.clone();
    event["type"] = json!("ask_settled");
    event["uuid"] = json!("settlement-node");
    event["state"] = json!(state);
    event["answer"] = json!(answer);
    event
}

fn snapshot(events: Vec<Value>) -> WingEvent {
    sync_event_with_status(SessionStatus::Waiting, vec![], None, vec![], events, None)
}

fn press(app: &mut App, code: KeyCode) {
    app.handle_key(key(code));
}

fn replies(app: &mut App) -> Vec<(String, String)> {
    app.drain_intents()
        .into_iter()
        .filter_map(|intent| match intent {
            AppIntent::SendMessage {
                content,
                tool_call_id,
                ..
            } => Some((tool_call_id.expect("ask reply route"), content)),
            _ => None,
        })
        .collect()
}

#[test]
fn successive_snapshots_keep_the_committed_choice_and_the_visible_editor_cursor() {
    let mut event = ask("call", Some("round"));
    event["questions"].as_array_mut().unwrap().insert(
        0,
        json!({
            "id": "platform", "header": "Platform", "question": "Which platform?",
            "options": [{"label": "Linux"}, {"label": "Mac"}]
        }),
    );
    let mut app = test_app();
    app.handle_event(serde_json::from_value(event.clone()).unwrap());
    press(&mut app, KeyCode::Down);
    press(&mut app, KeyCode::Enter);
    app.handle_paste("a文Z");
    press(&mut app, KeyCode::Left);

    let mut terminal = test_terminal(100, 36);
    let sync = snapshot(vec![event]);
    let WingEvent::SyncSession(ref history) = sync else {
        unreachable!()
    };
    let refresh = WingEvent::SessionHistoryRefreshed(history.clone());
    for event in [sync, refresh] {
        app.handle_event(event);
        draw(&mut app, &mut terminal);
        let frame = terminal.backend().buffer();
        let text = frame_text(frame);
        assert!(text.contains("a文 Z"), "{text}");
        assert!(
            frame
                .content()
                .iter()
                .any(|cell| { cell.symbol() == "Z" && cell.modifier.contains(Modifier::REVERSED) }),
            "editor cursor is after 文: {text}"
        );
        assert_eq!(app.ask_panels.len(), 1);
        assert!(replies(&mut app).is_empty());
    }

    press(&mut app, KeyCode::Char('中'));
    press(&mut app, KeyCode::Enter);
    assert!(replies(&mut app).is_empty());
    press(&mut app, KeyCode::Enter);
    assert_eq!(
        replies(&mut app),
        [("call".into(), "Platform: Mac\nNotes: a文中Z".into())]
    );
    assert!(app.ask_panels.is_empty());
}

#[test]
fn restored_toggles_and_cancel_focus_survive_a_snapshot_wait() {
    let mut event = ask("call", Some("round"));
    event["questions"][0]["multiSelect"] = json!(true);
    event["questions"][0]["options"] = json!([{"label": "Alpha"}, {"label": "Beta"}]);
    let mut app = test_app();
    app.handle_event(snapshot(vec![event.clone()]));
    press(&mut app, KeyCode::Char(' '));
    press(&mut app, KeyCode::Down);
    press(&mut app, KeyCode::Char(' '));
    app.handle_event(snapshot(vec![event.clone()]));
    let mut terminal = test_terminal(100, 36);
    draw(&mut app, &mut terminal);
    let text = frame_text(terminal.backend().buffer());
    assert!(
        text.contains("[x] Alpha") && text.contains("[x] Beta"),
        "{text}"
    );

    press(&mut app, KeyCode::Enter);
    press(&mut app, KeyCode::Down);
    app.set_connected(false);
    press(&mut app, KeyCode::Enter);
    assert!(replies(&mut app).is_empty());
    app.await_session_snapshot("test-session".into());
    app.set_connected(true);
    press(&mut app, KeyCode::Enter);
    assert!(replies(&mut app).is_empty());
    app.handle_event(snapshot(vec![event]));
    draw(&mut app, &mut terminal);
    let text = frame_text(terminal.backend().buffer());
    assert!(text.contains("Submit your answers?"), "{text}");
    assert!(text.contains("❯ 2. Cancel"), "{text}");
    assert_eq!(app.ask_panels[0].confirm_cursor, 1);
    press(&mut app, KeyCode::Enter);
    assert_eq!(
        replies(&mut app),
        [("call".into(), ASK_CANCEL_CONTENT.into())]
    );
}

#[test]
fn ambiguous_or_changed_rounds_start_without_local_input() {
    let open = ask("call", Some("round"));
    let missing_uuid = ask("call", None);
    let blank_uuid = ask("call", Some(" \t"));
    let blank_call = ask(" ", Some("round"));
    let same_call = ask("call", Some("another-round"));
    let same_uuid = ask("other-call", Some("round"));
    let mut changed = open.clone();
    changed["questions"][0]["options"] = json!([{"label": "New", "description": "New option"}]);
    for (label, old, new) in [
        ("new UUID", vec![open.clone()], vec![same_call.clone()]),
        (
            "old UUID missing",
            vec![missing_uuid.clone()],
            vec![open.clone()],
        ),
        ("new UUID missing", vec![open.clone()], vec![missing_uuid]),
        ("blank UUID", vec![blank_uuid.clone()], vec![blank_uuid]),
        ("blank call", vec![blank_call.clone()], vec![blank_call]),
        (
            "different call",
            vec![open.clone()],
            vec![same_uuid.clone()],
        ),
        ("changed question", vec![open.clone()], vec![changed]),
        (
            "old shared call",
            vec![open.clone(), same_call.clone()],
            vec![open.clone()],
        ),
        (
            "old shared UUID",
            vec![open.clone(), same_uuid.clone()],
            vec![open.clone()],
        ),
        (
            "new shared call",
            vec![open.clone()],
            vec![open.clone(), same_call],
        ),
        (
            "new shared UUID",
            vec![open.clone()],
            vec![open.clone(), same_uuid],
        ),
    ] {
        let mut app = test_app();
        app.handle_event(snapshot(old));
        app.handle_paste("private draft");
        assert_eq!(
            app.ask_panels[0].states[0].draft, "private draft",
            "{label}"
        );
        let count = new.len();
        app.handle_event(snapshot(new));
        assert_eq!(app.ask_panels.len(), count, "{label}");
        for panel in &app.ask_panels {
            assert!(panel.states[0].draft.is_empty(), "{label}");
        }
        assert!(
            !transcript_lines(&mut app)
                .join("\n")
                .contains("private draft"),
            "{label}"
        );
        assert!(replies(&mut app).is_empty(), "{label}");
    }
}

#[test]
fn removed_or_submitted_progress_does_not_reappear() {
    let event = ask("call", Some("round"));
    for transition in ["omitted", "submitted", "switch"] {
        let mut app = test_app();
        app.handle_event(snapshot(vec![event.clone()]));
        app.handle_paste("discard me");
        match transition {
            "omitted" => app.handle_event(snapshot(vec![])),
            "submitted" => {
                press(&mut app, KeyCode::Enter);
                press(&mut app, KeyCode::Enter);
                assert_eq!(
                    replies(&mut app),
                    [("call".into(), "Notes: discard me".into())]
                );
            }
            "switch" => {
                let WingEvent::SyncSession(mut other) = snapshot(vec![event.clone()]) else {
                    unreachable!()
                };
                other.session_id = "other-session".into();
                app.await_session_snapshot(other.session_id.clone());
                app.handle_event(WingEvent::SyncSession(other));
                assert_eq!(app.session_id(), Some("other-session"));
                assert!(app.ask_panels[0].states[0].draft.is_empty());
                app.await_session_snapshot("test-session".into());
            }
            _ => unreachable!(),
        }
        app.handle_event(snapshot(vec![event.clone()]));
        assert_eq!(app.ask_panels.len(), 1);
        assert!(app.ask_panels[0].states[0].draft.is_empty(), "{transition}");
        assert!(replies(&mut app).is_empty(), "{transition}");
    }
}

#[test]
fn settlement_discards_drafts_and_preserves_the_authoritative_record() {
    let event = ask("call", Some("round"));
    for (state, expected, answer) in [
        (
            "answered",
            AskEndState::Answered,
            Some("Notes: remote reply"),
        ),
        ("expired", AskEndState::Expired, None),
        ("cancelled", AskEndState::Cancelled, None),
        ("interrupted", AskEndState::Interrupted, None),
    ] {
        let mut app = test_app();
        app.handle_event(snapshot(vec![event.clone()]));
        app.handle_paste("discard me");
        app.handle_event(snapshot(vec![settlement(&event, state, answer)]));
        assert!(app.ask_panels.is_empty());
        let ChatCell::Ask(card) = app.chat.cells[0].cell() else {
            panic!("missing history card")
        };
        assert_eq!(card.panel.settled, Some(expected));
        assert_eq!(card.panel.answer.as_deref(), answer);
        assert!(card.panel.states[0].draft.is_empty());
        assert!(replies(&mut app).is_empty());
    }
}

#[test]
fn snapshot_reorders_queued_rounds_and_keeps_earlier_settled_cards() {
    let earlier_b = ask("b", Some("b-previous"));
    let a = ask("a", Some("a-open"));
    let b = ask("b", Some("b-open"));
    let mut app = test_app();
    app.handle_event(snapshot(vec![a.clone(), b.clone()]));
    app.handle_paste("draft a");
    app.handle_event(snapshot(vec![b.clone(), a.clone()]));
    assert_eq!(app.ask_panels[0].tool_call_id, "b");
    assert_eq!(app.ask_panels[1].states[0].draft, "draft a");
    app.handle_paste("draft b");
    app.handle_event(snapshot(vec![
        settlement(&earlier_b, "answered", Some("Notes: prior b")),
        settlement(&a, "answered", Some("Notes: remote a")),
        b,
    ]));
    assert_eq!(app.ask_panels.len(), 1);
    assert_eq!(app.ask_panels[0].tool_call_id, "b");
    assert_eq!(app.ask_panels[0].states[0].draft, "draft b");
    let text = transcript_lines(&mut app).join("\n");
    for content in ["prior b", "remote a", "draft b"] {
        assert!(text.contains(content), "{text}");
    }
    assert!(!text.contains("draft a"), "{text}");
    assert!(replies(&mut app).is_empty());
    press(&mut app, KeyCode::Enter);
    press(&mut app, KeyCode::Enter);
    assert_eq!(replies(&mut app), [("b".into(), "Notes: draft b".into())]);
}

#[test]
fn an_identical_replayed_node_is_registered_once_without_its_previous_progress() {
    let event = ask("call", Some("round"));
    let mut app = test_app();
    app.handle_event(snapshot(vec![event.clone()]));
    app.handle_paste("discard me");
    app.handle_event(snapshot(vec![event.clone(), event]));
    assert_eq!(app.ask_panels.len(), 1);
    assert_eq!(cell_kinds(&app), ["ask"]);
    assert!(app.ask_panels[0].states[0].draft.is_empty());
    assert!(replies(&mut app).is_empty());
}

#[test]
fn an_ask_settled_in_the_same_snapshot_cannot_reclaim_its_draft() {
    let event = ask("call", Some("round"));
    let expired = settlement(&event, "expired", None);
    let mut empty_settlement = expired.clone();
    empty_settlement["questions"] = json!([]);
    for events in [
        vec![event.clone(), expired.clone()],
        vec![event.clone(), event.clone(), expired.clone()],
        vec![event.clone(), expired, event.clone()],
        vec![event.clone(), empty_settlement],
    ] {
        let mut app = test_app();
        app.handle_event(snapshot(vec![event.clone()]));
        app.handle_paste("discard me");
        press(&mut app, KeyCode::Enter);
        app.handle_event(snapshot(events));
        assert!(app.ask_panels.is_empty());
        assert_eq!(cell_kinds(&app), ["ask"]);
        let ChatCell::Ask(card) = app.chat.cells[0].cell() else {
            panic!("missing history card")
        };
        assert_eq!(card.panel.settled, Some(AskEndState::Expired));
        assert!(card.panel.states[0].draft.is_empty());
        assert!(replies(&mut app).is_empty());
    }
}
