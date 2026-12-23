use std::fmt::Write;

use serde_json::Value;

use crate::boundary::{Result, services::WakeSignal};

use super::invalid;

const MESSAGE_LIMIT: usize = 2000;
const EMPTY_TEXT: &str = "(no text)";

pub(super) fn session(signal: WakeSignal) -> Result<String> {
    match signal {
        WakeSignal::TurnResult(event) => {
            let sid = event.session_id.as_deref().unwrap_or_default();
            let subtype = event.fields.get("subtype").and_then(Value::as_str);
            let turns = event.fields.get("num_turns").and_then(Value::as_i64);
            let duration = event.fields.get("duration_ms").and_then(Value::as_i64);
            let (Some(subtype), Some(turns), Some(duration)) = (subtype, turns, duration) else {
                return Err(invalid(
                    "turn_result wake requires subtype, num_turns and duration_ms",
                ));
            };
            let text = match event.fields.get("result") {
                None | Some(Value::Null) => EMPTY_TEXT,
                Some(Value::String(text)) if text.trim().is_empty() => EMPTY_TEXT,
                Some(Value::String(text)) => text.trim(),
                Some(_) => return Err(invalid("turn_result wake result must be text or null")),
            };
            let mut body = text.chars();
            let brief: String = body.by_ref().take(MESSAGE_LIMIT).collect();
            let ellipsis = if body.next().is_some() { "…" } else { "" };
            let seconds = duration as f64 / 1000.0;
            Ok(format!(
                "[wing] session {sid} finished (subtype={subtype}, turns={turns}, {seconds:.1}s)\n\n\
                 Last message:\n{brief}{ellipsis}\n\nInspect:   wing tail {sid}\n\
                 Continue:  wing run -r {sid} -p \"...\""
            ))
        }
        WakeSignal::Ask(event) => {
            let sid = event.session_id.as_deref().unwrap_or_default();
            let call = event.fields.get("tool_call_id").and_then(Value::as_str);
            let questions = event.fields.get("questions").and_then(Value::as_array);
            let (Some(call), Some(questions)) = (call.filter(|id| !id.is_empty()), questions)
            else {
                return Err(invalid("ask wake requires tool_call_id and questions"));
            };
            Ok(ask(sid, call, questions))
        }
    }
}

fn ask(sid: &str, call: &str, questions: &[Value]) -> String {
    let mut envelope = format!(
        "[wing] session {sid} is waiting for your answer (tool_call_id={call})\n\nQuestion:\n"
    );
    let mut has_question = false;
    let mut headers = Vec::new();
    for question in questions {
        let raw = field(question, "question");
        let raw_header = field(question, "header");
        let header = raw_header.trim();
        let id = field(question, "id").trim();
        let hint = if raw_header.is_empty() { id } else { header };
        if !raw.is_empty() && !hint.is_empty() {
            headers.push(hint);
        }
        let text = raw.trim();
        if text.is_empty() {
            continue;
        }
        has_question = true;
        envelope.push_str("- ");
        if !header.is_empty() {
            let _ = write!(envelope, "[{header}] ");
        }
        envelope.push_str(text);
        if let Some(options) = question.get("options").and_then(Value::as_array) {
            let labels: Vec<_> = options
                .iter()
                .map(|option| field(option, "label").trim())
                .filter(|label| !label.is_empty())
                .collect();
            if !labels.is_empty() {
                let _ = write!(envelope, "  ({})", labels.join(" / "));
            }
        }
        envelope.push('\n');
    }
    if !has_question {
        let _ = writeln!(envelope, "- {EMPTY_TEXT}");
    }
    let example = match headers.as_slice() {
        [one] => format!("{one}: <answer>"),
        _ => "<header>: <answer>  # 每题一行".to_owned(),
    };
    let _ = write!(
        envelope,
        "\nAnswer: wing run -r {sid} --tool-call-id {call} -p \"{example}\""
    );
    envelope
}

fn field<'a>(value: &'a Value, name: &str) -> &'a str {
    value.get(name).and_then(Value::as_str).unwrap_or_default()
}

pub(super) fn timer(spec: &str, ordinal: i64, prompt: &str) -> String {
    format!("[wing] scheduled wake ({spec}, #{ordinal})\n\n{prompt}")
}
