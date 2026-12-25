use serde::ser::Error as _;
use serde_json::Value;

use crate::boundary::{event::Event, json::nonempty_containers_within};

// Pydantic-core 2.50.5 guards inferred containers inside HistoryToolCall.arguments.
// The WS model dump charges one more entry than the HTTP JSON writer. Empty leaves use no entry.
pub(super) const HTTP_ARGUMENT_DEPTH: usize = 254;
const WS_ARGUMENT_DEPTH: usize = 253;

pub(super) fn check_messages(messages: &[Value], depth: usize) -> serde_json::Result<()> {
    for message in messages {
        check_message(message, depth)?;
    }
    Ok(())
}

fn check_message(message: &Value, depth: usize) -> serde_json::Result<()> {
    let Some(calls) = message.get("tool_calls").and_then(Value::as_array) else {
        return Ok(());
    };
    for fields in calls
        .iter()
        .filter_map(|call| call.get("arguments").and_then(Value::as_object))
    {
        if !fields
            .values()
            .all(|value| nonempty_containers_within(value, depth))
        {
            return Err(serde_json::Error::custom(
                "maximum history arguments serialization depth exceeded",
            ));
        }
    }
    Ok(())
}

pub(crate) fn snapshot_encodable(event: &Event) -> bool {
    snapshot_depth(event).inspect_err(|error| {
        tracing::warn!(%error, kind = %event.kind, session_id = ?event.session_id, "Session snapshot could not be encoded");
    }).is_ok()
}

pub(crate) fn snapshot_depth(event: &Event) -> serde_json::Result<()> {
    let messages = event
        .fields
        .get("messages")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default();
    check_messages(messages, WS_ARGUMENT_DEPTH).and_then(|()| {
        event
            .fields
            .get("uncommitted")
            .map_or(Ok(()), |row| check_message(row, WS_ARGUMENT_DEPTH))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn native_http_and_ws_charge_different_entries_for_history_arguments() {
        for leaf in [Value::Bool(true), json!({}), json!([])] {
            for depth in [253, 254, 255] {
                let mut tree = leaf.clone();
                for level in 0..depth {
                    tree = if level % 2 == 0 {
                        Value::Array(vec![tree])
                    } else {
                        Value::Object(serde_json::Map::from_iter([("k".into(), tree)]))
                    };
                }
                let mut message = json!({"tool_calls":[{"arguments":{}}]});
                message["tool_calls"][0]["arguments"]["tree"] = tree;
                let messages = [message];
                assert_eq!(
                    check_messages(&messages, HTTP_ARGUMENT_DEPTH).is_ok(),
                    depth <= 254
                );
                assert_eq!(
                    check_messages(&messages, WS_ARGUMENT_DEPTH).is_ok(),
                    depth <= 253
                );
            }
        }
    }
}
