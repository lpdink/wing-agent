//! Exercise the Go queue bytes before any JSON value tree can round their numbers.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Instant;

use serde::Deserialize;
use serde_json::Value;
use wing::app::replay::{AskAnchors, replay_messages};
use wing::gateway::{ChunkEnvelope, Reassembler, chunk::Outcome};
use wing::protocol::{SessionMessage, WingEvent};
use wing::stdio::{OutputFormat, renderer::StdioRenderer, stdout::StdoutSink};
use wing::ui::chat_view::ChatView;

const NUMBERS: &str = include_str!("fixtures/wire_numbers.jsonl");
const NORMAL: &str = include_str!("fixtures/sync_session_chunked.jsonl");

#[derive(Deserialize)]
struct Header {
    #[serde(rename = "type")]
    kind: String,
    request_id: String,
}

fn delivered(outcome: Outcome) -> Vec<WingEvent> {
    match outcome {
        Outcome::Deliver(events) => events,
        other => panic!("expected delivery, got {other:?}"),
    }
}

fn assert_args(case: &str, args: &Value) {
    assert_eq!(args["path"], "read.txt");
    let value = &args["value"];
    match case {
        "integer" => assert_eq!(value, 1),
        "finite" => assert_eq!(value.as_f64(), Some(10000.0)),
        "overflow" => assert_eq!(value, "[number: 1e400]"),
        "underflow" => assert_eq!(value, "[number: 1e-500]"),
        "decimal" => assert_eq!(value, "[number: 1.234567890123456789]"),
        "nested" => {
            let item = &value[0];
            assert_eq!(item["literal"], "1e400");
            assert_eq!(item["usage"]["prompt_tokens"], "[number: 1e400]");
            let numbers = &item["numbers"];
            assert_eq!(numbers[0], "[number: 1e-500]");
            assert_eq!(numbers[1], "[number: 1.234567890123456789]");
            assert_eq!(numbers[2].as_u64(), Some(9_007_199_254_740_993));
            assert_eq!(numbers[3], "[number: 18446744073709551616]");
        }
        other => panic!("unverified tool argument case {other}"),
    }
}

fn assert_tool(case: &str, event: &WingEvent) {
    match event {
        WingEvent::ToolCall {
            tool_call_id,
            tool_args,
            ..
        }
        | WingEvent::ToolCallResult {
            tool_call_id,
            tool_args,
            ..
        } => {
            assert_eq!(tool_call_id, "exact-read");
            assert_args(case, tool_args);
        }
        WingEvent::AssistantTurn { content_blocks, .. } => {
            assert_eq!(content_blocks[0]["id"], "exact-read");
            assert_args(case, &content_blocks[0]["input"]);
        }
        WingEvent::SyncSession(snap) | WingEvent::SessionHistoryRefreshed(snap) => {
            assert_eq!(snap.messages[0]["content"], "read the selected file");
            let raw = if let Some(pending) = &snap.uncommitted {
                assert!(snap.status.turn_in_flight());
                assert_eq!(snap.messages.len(), 1);
                pending
            } else {
                assert!(!snap.status.turn_in_flight());
                assert_eq!(snap.messages.len(), 3);
                let result = SessionMessage::from_json(&snap.messages[2]).unwrap();
                assert_eq!(result.tool_call_id.as_deref(), Some("exact-read"));
                assert_eq!(result.tool_success, Some(true));
                assert_eq!(result.content, "read succeeded");
                let mut chat = ChatView::new();
                replay_messages(&mut chat, &snap.messages, &mut AskAnchors::default());
                assert!(chat.tool_call_index("exact-read").is_some());
                &snap.messages[1]
            };
            let message = SessionMessage::from_json(raw).unwrap();
            let [call] = message.tool_calls() else {
                panic!("missing replay call");
            };
            assert_eq!(call.id, "exact-read");
            assert_args(case, call.arguments.as_ref().unwrap());
        }
        WingEvent::Text { content, .. } => assert_eq!(content, "after tool"),
        other => panic!("unexpected {case} event {other:?}"),
    }
}

fn assert_counts(case: &str, event: &WingEvent) {
    let (total, individual) = match case {
        "usage-control" => (120, 120),
        "usage-overflow" | "usage-exponent" => (i64::MAX, 0),
        other => panic!("unverified count case {other}"),
    };
    match event {
        WingEvent::SyncSession(snap) | WingEvent::SessionHistoryRefreshed(snap) => {
            let usage = snap.usage.as_ref().unwrap();
            assert_eq!(usage.prompt_tokens, total);
            assert_eq!(usage.completion_tokens, 7);
            assert_eq!(snap.messages[0]["content"], "read the selected file");
        }
        WingEvent::AssistantTurn { usage, .. } | WingEvent::TurnResult { usage, .. } => {
            let usage = usage.as_ref().unwrap();
            assert_eq!(usage["input_tokens"], individual);
            assert_eq!(usage["output_tokens"], 7);
        }
        WingEvent::LlmCallMetrics {
            prompt_tokens,
            completion_tokens,
            ..
        }
        | WingEvent::AsideDone {
            prompt_tokens,
            completion_tokens,
            ..
        }
        | WingEvent::CompactDone {
            original_tokens: prompt_tokens,
            compressed_tokens: completion_tokens,
            ..
        } => {
            assert_eq!((*prompt_tokens, *completion_tokens), (individual, 7));
        }
        WingEvent::Done { .. } => {}
        other => panic!("unexpected {case} event {other:?}"),
    }
}

#[test]
fn plain_and_reassembled_go_frames_keep_tool_arguments_and_bounded_counts() {
    let mut reader = Reassembler::default();
    let mut lines = NUMBERS.lines();
    let mut cases = BTreeMap::<String, Vec<_>>::new();
    while let Some(line) = lines.next() {
        let header: Header = serde_json::from_str(line).unwrap();
        let mut events = delivered(reader.on_text(line));
        assert_eq!(events.len(), 1);
        let event = events.pop().unwrap();
        assert_eq!(event.event_type(), header.kind);
        assert_eq!(event.request_id(), Some(header.request_id.as_str()));
        if header.request_id.starts_with("usage-") {
            assert_counts(&header.request_id, &event);
        } else {
            assert_tool(&header.request_id, &event);
        }
        cases
            .entry(header.request_id)
            .or_default()
            .push(event.event_type());
        if matches!(event, WingEvent::SyncSession(_)) {
            let mut bytes = String::new();
            loop {
                let frame = lines.next().unwrap();
                let part = ChunkEnvelope::parse(frame).unwrap();
                bytes.push_str(&part.data);
                let result = reader.on_text(frame);
                if part.index + 1 < part.count {
                    assert!(matches!(result, Outcome::Pending));
                    continue;
                }
                assert_eq!(bytes, line);
                let joined = delivered(result);
                assert_eq!(joined.len(), 1);
                assert_eq!(
                    serde_json::to_value(&joined[0]).unwrap(),
                    serde_json::to_value(&event).unwrap()
                );
                break;
            }
        }
    }
    for case in [
        "integer",
        "finite",
        "overflow",
        "underflow",
        "decimal",
        "nested",
    ] {
        assert_eq!(
            cases[case],
            [
                "sync_session",
                "assistant_turn",
                "tool_call",
                "tool_call_result",
                "sync_session",
                "session_history_refreshed",
                "text"
            ]
        );
    }
    for case in ["usage-control", "usage-overflow", "usage-exponent"] {
        assert_eq!(
            cases[case],
            [
                "sync_session",
                "session_history_refreshed",
                "llm_call_metrics",
                "assistant_turn",
                "turn_result",
                "aside_done",
                "compact_done",
                "done"
            ]
        );
    }
}

#[test]
fn buffered_go_frames_preserve_order_and_values() {
    let mut reader = Reassembler::default();
    let mut chunks = NORMAL.lines();
    chunks.next().unwrap();
    let last = chunks.next_back().unwrap();
    for chunk in chunks {
        assert!(matches!(reader.on_text(chunk), Outcome::Pending));
    }
    let mut plain = Reassembler::default();
    let mut expected = Vec::new();
    for line in NUMBERS
        .lines()
        .filter(|s| ChunkEnvelope::parse(s).is_none())
    {
        assert!(matches!(reader.on_text(line), Outcome::Pending));
        expected.extend(delivered(plain.on_text(line)));
    }
    let events = delivered(reader.on_text(last));
    assert!(matches!(&events[0], WingEvent::SyncSession(_)));
    assert_eq!(expected.len(), 66);
    assert_eq!(
        serde_json::to_value(&events[1..]).unwrap(),
        serde_json::to_value(expected).unwrap()
    );
}

#[test]
fn stream_json_shows_exact_tokens_for_tool_arguments() {
    let (reader, writer) = std::io::pipe().unwrap();
    let output = std::thread::spawn(move || std::io::read_to_string(reader).unwrap());
    let mut renderer = StdioRenderer::new(
        OutputFormat::StreamJson,
        Instant::now(),
        "numeric".into(),
        Arc::new(StdoutSink::new(Box::new(writer))),
        false,
    );
    let mut reader = Reassembler::default();
    for line in NUMBERS
        .lines()
        .filter(|s| ChunkEnvelope::parse(s).is_none())
    {
        for event in delivered(reader.on_text(line)) {
            if matches!(event, WingEvent::AssistantTurn { .. })
                && event.request_id() == Some("nested")
            {
                assert!(!renderer.handle_event(&event));
            }
        }
    }
    drop(renderer);
    let row: Value = serde_json::from_str(&output.join().unwrap()).unwrap();
    let block = &row["message"]["content"][0];
    assert_eq!(block["id"], "exact-read");
    assert_args("nested", &block["input"]);
}
