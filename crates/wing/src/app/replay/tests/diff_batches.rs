use std::time::Instant;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use ratatui::buffer::Cell;
use ratatui::layout::Rect;
use serde_json::{Value, json};

use super::*;
use crate::app::{App, AppIntent};
use crate::protocol::{EventMeta, SessionSnapshot, SessionStatus};

fn tool(id: &str, name: &str, arguments: Value) -> Value {
    json!({"id": id, "name": name, "arguments": arguments})
}

fn assistant(content: &str, tool_calls: Vec<Value>) -> Value {
    json!({"role": "assistant", "content": content, "tool_calls": tool_calls})
}

fn diff(id: &str, i: usize) -> Value {
    json!({
        "type": "diff_content", "tool_call_id": id, "path": "f.txt",
        "created_at": "2026-01-01T00:00:00", "request_id": "fixture",
        "old_text": format!("old {i}"), "new_text": format!("new {i}"),
        "old_start_line": i * 2 + 1, "new_start_line": i * 3 + 1,
    })
}

fn assert_diff(cell: &ChatCell, event: &Value) {
    let ChatCell::Diff(diff) = cell else {
        panic!("missing window: {event}")
    };
    assert_eq!(diff.path, event["path"].as_str().unwrap());
    assert_eq!(diff.old_text.as_deref(), event["old_text"].as_str());
    assert_eq!(diff.new_text, event["new_text"].as_str().unwrap());
    assert_eq!(
        diff.old_start_line as u64,
        event["old_start_line"].as_u64().unwrap()
    );
    assert_eq!(
        diff.new_start_line as u64,
        event["new_start_line"].as_u64().unwrap()
    );
}

#[test]
fn replay_diff_runs_preserve_large_transcripts() {
    for count in [0, 1, 3, 512, 1024, 2048, 4096, 8192] {
        for suffix in [0, 128] {
            let mut chat = ChatView::new();
            let mut anchors = AskAnchors::default();
            let messages: Vec<_> = (0..=suffix)
                .map(|i| {
                    assistant(
                        "",
                        vec![tool(&format!("tool-{i}"), "Edit", json!({"path": "f.txt"}))],
                    )
                })
                .collect();
            let events: Vec<_> = (0..count).map(|i| diff("tool-0", i)).collect();
            replay_messages(&mut chat, &messages, &mut anchors);
            assert_eq!(anchors.position("tool-0"), Some(1));
            #[cfg(debug_assertions)]
            ChatView::take_replay_diff_work();
            assert!(replay_events(&mut chat, &events, &mut anchors).is_empty());
            #[cfg(debug_assertions)]
            let expected = match (count, suffix) {
                (0, _) => (0, 0, 0),
                (_, 0) => (1, 1, 0),
                _ => (1, 130, 1),
            };
            #[cfg(debug_assertions)]
            assert_eq!(
                ChatView::take_replay_diff_work(),
                expected,
                "{count} windows, {suffix} suffix cards"
            );
            assert_eq!(chat.len(), 1 + count + suffix);
            for (i, event) in events.iter().enumerate() {
                assert_diff(chat.cells[i + 1].cell(), event);
            }
            for (i, (id, at)) in anchors.0.iter().enumerate() {
                assert_eq!(id, &format!("tool-{i}"));
                assert_eq!(*at, 1 + i + count);
            }
        }
    }
}

fn single_window_events(events: &[Value]) -> Vec<Value> {
    // Ignored events keep the original single-window path active without changing replay semantics.
    events
        .iter()
        .flat_map(|event| [event.clone(), json!({"type": "fixture_boundary"})])
        .collect()
}

#[test]
fn replay_diff_runs_preserve_adjacent_orphans_at_the_tail() {
    let messages = [assistant(
        "",
        vec![tool("a", "Edit", json!({"path": "f.txt"}))],
    )];
    let events = [
        diff("a", 1),
        diff("a", 2),
        diff("missing", 3),
        diff("missing", 4),
        diff("a", 5),
        diff("a", 6),
    ];
    for events in [events.to_vec(), single_window_events(&events)] {
        let mut chat = ChatView::new();
        let mut anchors = AskAnchors::default();
        replay_messages(&mut chat, &messages, &mut anchors);
        replay_events(&mut chat, &events, &mut anchors);
        assert_eq!(chat.len(), 7);
        assert_eq!(anchors.position("a"), Some(3));
        for (i, id) in ["a", "a", "missing", "missing", "a", "a"]
            .into_iter()
            .enumerate()
        {
            assert_diff(chat.cells[i + 1].cell(), &diff(id, i + 1));
        }
    }
}

fn ask(id: &str, question: &str, settled: bool) -> Value {
    let mut event = json!({
        "type": "ask", "created_at": "2026-01-01T00:00:00", "request_id": "fixture",
        "tool_call_id": id,
        "questions": [{"id": "q", "question": question, "options": [{"label": "yes"}, {"label": "no"}]}],
    });
    if settled {
        event["type"] = json!("ask_settled");
        event["state"] = json!("answered");
        event["answer"] = json!("q: yes");
    }
    event
}

fn mixed_snapshot(events: Vec<Value>) -> SessionSnapshot {
    SessionSnapshot {
        session_id: "fixture".into(),
        messages: vec![
            assistant(
                "before",
                vec![tool(
                    "a",
                    TOOL_TODO,
                    json!({"todos": [{"content": "keep the task", "status": "pending"}]}),
                )],
            ),
            json!({"role": "tool", "tool_call_id": "a", "content": "updated"}),
            assistant(
                "",
                vec![
                    tool("done", "AskUserQuestion", json!({})),
                    tool("pending", "AskUserQuestion", json!({})),
                ],
            ),
            assistant("between", vec![tool("b", "Edit", json!({"path": "f.txt"}))]),
            assistant("after", vec![]),
        ],
        pending_user_messages: vec![],
        uncommitted: Some(assistant("still running", vec![])),
        uncommitted_tools: vec![
            json!({"tool_call_id": "stream", "tool_name": "Read", "args_fragment": "{\"path\":\"f.txt"}),
        ],
        events,
        status: SessionStatus::Working,
        turn_started_at: None,
        tool_execution_timings: Default::default(),
        agent: None,
        name: None,
        draft: None,
        usage: None,
        meta: EventMeta {
            created_at: "2026-01-01T00:00:00".into(),
            session_id: Some("fixture".into()),
            request_id: "fixture".into(),
        },
    }
}

fn transcript(chat: &ChatView) -> Vec<Value> {
    chat.cells
        .iter()
        .map(|cell| match cell.cell() {
            ChatCell::ToolCall(call) => json!(["tool", call.tool_call_id]),
            ChatCell::Diff(diff) => json!([
                "diff",
                diff.path,
                diff.old_text,
                diff.new_text,
                diff.old_start_line,
                diff.new_start_line
            ]),
            ChatCell::Todo(todo) => json!(["todo", todo.items[0].content]),
            ChatCell::Ask(ask) => json!([
                "ask",
                ask.panel.tool_call_id,
                ask.panel.settled,
                ask.panel.questions[0].question
            ]),
            ChatCell::AssistantMessage(text) => json!(["text", text]),
            ChatCell::Separator => json!(["separator"]),
            unexpected => panic!("unexpected replay cell: {unexpected:?}"),
        })
        .collect()
}

fn chat_frame(app: &mut App, terminal: &mut Terminal<TestBackend>, now: Instant) -> Vec<Cell> {
    app.draw_at(terminal, now).unwrap();
    let area = app.chat.geometry().area;
    let buffer = terminal.backend().buffer();
    (area.top()..area.bottom())
        .flat_map(|y| (area.left()..area.right()).map(move |x| buffer[(x, y)].clone()))
        .collect()
}

fn compare_frames(app: &mut App, singles: &mut App) {
    let mut actual = Terminal::new(TestBackend::new(80, 50)).unwrap();
    let mut expected = Terminal::new(TestBackend::new(80, 50)).unwrap();
    let now = Instant::now();
    assert_eq!(
        chat_frame(app, &mut actual, now),
        chat_frame(singles, &mut expected, now)
    );
    app.chat.jump_top();
    singles.chat.jump_top();
    let first_frame = chat_frame(app, &mut actual, now);
    let text: String = first_frame.iter().map(Cell::symbol).collect();
    assert!(text.contains("@@") && text.contains("new 1"));
    assert_eq!(first_frame, chat_frame(singles, &mut expected, now));
    for width in [40, 80] {
        for term in [&mut actual, &mut expected] {
            term.backend_mut().resize(width, 50);
            term.resize(Rect::new(0, 0, width, 50)).unwrap();
        }
        assert_eq!(
            chat_frame(app, &mut actual, now),
            chat_frame(singles, &mut expected, now)
        );
        assert_eq!(app.chat.content_height(), singles.chat.content_height());
    }
    app.chat.jump_bottom();
    singles.chat.jump_bottom();
    assert_eq!(
        chat_frame(app, &mut actual, now),
        chat_frame(singles, &mut expected, now)
    );
}

#[test]
fn replay_diff_runs_match_single_inserts_on_sync_and_refresh() {
    let events = vec![
        diff("a", 1),
        diff("a", 2),
        diff("b", 3),
        diff("b", 4),
        diff("a", 5),
        diff("a", 6),
        json!({"type": "diff_content", "tool_call_id": "a", "path": "missing metadata and text"}),
        diff("a", 7),
        diff("a", 8),
        json!({"type": "future_replay_event"}),
        diff("a", 9),
        diff("a", 10),
        ask("done", "already answered?", true),
        diff("a", 11),
        diff("a", 12),
        ask("pending", "continue?", false),
        diff("a", 13),
        diff("a", 14),
        diff("missing", 15),
        diff("missing", 16),
        diff("a", 17),
        diff("a", 18),
    ];
    let snapshot = mixed_snapshot(events);
    let reference = mixed_snapshot(single_window_events(&snapshot.events));
    let mut app = App::new("fixture".into(), Default::default(), None);
    let mut singles = App::new("fixture".into(), Default::default(), None);
    app.clear_welcome();
    singles.clear_welcome();
    for refresh in [false, true, true] {
        for (app, snapshot, _locations) in
            [(&mut app, &snapshot, 10), (&mut singles, &reference, 19)]
        {
            #[cfg(debug_assertions)]
            ChatView::take_replay_diff_work();
            app.handle_event(if refresh {
                WingEvent::SessionHistoryRefreshed(snapshot.clone())
            } else {
                WingEvent::SyncSession(snapshot.clone())
            });
            #[cfg(debug_assertions)]
            assert_eq!(ChatView::take_replay_diff_work().0, _locations);
            assert_eq!(app.ask_panels.len(), 1);
            assert_eq!(app.ask_panels[0].tool_call_id, "pending");
        }
        let rendered = transcript(&app.chat);
        assert_eq!(rendered, transcript(&singles.chat));
        assert_eq!(rendered[2], json!(["todo", "keep the task"]));
        let questions: Vec<_> = rendered.iter().filter(|cell| cell[0] == "ask").collect();
        assert_eq!(
            questions,
            [
                &json!(["ask", "done", "answered", "already answered?"]),
                &json!(["ask", "pending", null, "continue?"])
            ]
        );
        assert!(!rendered.iter().any(|cell| cell[0] == "separator"));
        compare_frames(&mut app, &mut singles);
    }

    // Reuse the warmed height cache, with ordinary and tool cells after the insertion point.
    let more = [diff("a", 19), diff("a", 20)];
    replay_events(&mut app.chat, &more, &mut AskAnchors::default());
    replay_events(
        &mut singles.chat,
        &single_window_events(&more),
        &mut AskAnchors::default(),
    );
    compare_frames(&mut app, &mut singles);

    for _ in 0..2 {
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    }
    let answers: Vec<_> = app
        .drain_intents()
        .into_iter()
        .filter_map(|intent| match intent {
            AppIntent::SendMessage {
                content,
                tool_call_id,
                ..
            } => Some((content, tool_call_id)),
            _ => None,
        })
        .collect();
    assert_eq!(
        answers,
        [("q: yes".to_string(), Some("pending".to_string()))]
    );
    assert!(app.ask_panels.is_empty());
}

#[test]
fn replay_diff_runs_warn_once_for_a_malformed_boundary() {
    use std::io::Read as _;

    let messages = [assistant(
        "",
        vec![tool("a", "Edit", json!({"path": "f.txt"}))],
    )];
    let events = [
        diff("a", 1),
        diff("a", 2),
        json!({"type": "diff_content", "tool_call_id": "a", "uuid": "broken-diff"}),
        diff("a", 3),
        diff("a", 4),
        json!({"type": "future_replay_event", "uuid": "future-event"}),
    ];
    let mut chat = ChatView::new();
    let mut anchors = AskAnchors::default();
    replay_messages(&mut chat, &messages, &mut anchors);

    let (mut log, writer) = std::io::pipe().unwrap();
    let subscriber = tracing_subscriber::fmt()
        .with_ansi(false)
        .with_max_level(tracing::Level::WARN)
        .with_writer(move || writer.try_clone().unwrap())
        .finish();
    tracing::subscriber::with_default(subscriber, || {
        tracing::callsite::rebuild_interest_cache();
        replay_events(&mut chat, &events, &mut anchors);
    });
    let mut output = String::new();
    log.read_to_string(&mut output).unwrap();
    assert_eq!(output.lines().count(), 1, "{output}");
    assert!(
        output.contains("history record skipped (unreadable replay event)"),
        "{output}"
    );
    assert!(
        output.contains("broken-diff") && output.contains("diff_content"),
        "{output}"
    );
    for (cell, event) in chat.cells[3..5].iter().zip(&events[3..5]) {
        assert_diff(cell.cell(), event);
    }
}
