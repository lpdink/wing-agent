use std::collections::BTreeSet;

use serde_json::Value;

use crate::boundary::event::Event;

const S4_TOOL_BATCH_LIMIT: usize = 64;

pub(super) fn with_pair_marker(
    replay: bool,
    mut kinds: Option<BTreeSet<String>>,
) -> (Option<BTreeSet<String>>, bool) {
    let private_assistant = replay
        && kinds.as_mut().is_some_and(|kinds| {
            kinds.contains("tool_result_turn") && kinds.insert("assistant_turn".to_owned())
        });
    (kinds, private_assistant)
}

#[derive(Default)]
pub(super) struct Cut {
    assistant: Option<(Value, chrono::NaiveDateTime)>,
    tools: BTreeSet<String>,
    request: Option<String>,
}

impl Cut {
    pub(super) fn observe(&mut self, event: &Event) -> bool {
        match event.kind.as_str() {
            "sync_session" | "session_history_refreshed" => {
                *self = Self::capture(event);
            }
            "assistant_turn" => {
                if self.assistant.take().is_some_and(|(stamp, built)| {
                    event.created_at <= built && event.fields.get("ts") == Some(&stamp)
                }) {
                    self.request = Some(event.request_id.clone());
                    return true;
                }
                *self = Self::default();
            }
            "tool_result_turn" if self.request.as_deref() == Some(&event.request_id) => {
                return event
                    .fields
                    .get("tool_use_id")
                    .and_then(Value::as_str)
                    .is_some_and(|id| self.tools.remove(id));
            }
            "turn_started" | "user_message_committed" | "turn_result" | "done" | "interrupted" => {
                *self = Self::default();
            }
            _ => {}
        }
        false
    }

    fn capture(event: &Event) -> Self {
        let Some(messages) = event.fields.get("messages").and_then(Value::as_array) else {
            return Self::default();
        };
        let mut tail = messages.iter().rev().peekable();
        let mut tools = BTreeSet::new();
        for _ in 0..S4_TOOL_BATCH_LIMIT {
            if tail.peek().is_none_or(|row| row["role"] != "tool") {
                break;
            }
            if let Some(id) = tail.next().and_then(|row| row["tool_call_id"].as_str()) {
                tools.insert(id.to_owned());
            }
        }
        // S4 copies the persisted message timestamp onto its post-commit assistant frame.
        let assistant = tail
            .next()
            .filter(|row| row["role"] == "assistant" && row.get("turn_result").is_none())
            .and_then(|row| row.get("ts"))
            .filter(|value| !value.is_null())
            .map(|value| (value.clone(), event.created_at));
        Self {
            assistant,
            tools,
            request: None,
        }
    }
}

#[cfg(test)]
mod tests;
