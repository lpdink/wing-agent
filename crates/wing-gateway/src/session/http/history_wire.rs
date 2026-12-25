use serde::ser::Error as _;
use serde_json::Value;

use crate::boundary::json::nonempty_containers_within;

// Pydantic-core 2.50.5 guards inferred containers inside HistoryToolCall.arguments.
// The WS model dump charges one more entry than the HTTP JSON writer. Empty leaves use no entry.
pub(super) const HTTP_ARGUMENT_DEPTH: usize = 254;
pub(crate) const WS_ARGUMENT_DEPTH: usize = 253;

pub(crate) fn check_messages(messages: &[Value], depth: usize) -> serde_json::Result<()> {
    for message in messages {
        check_message(message, depth)?;
    }
    Ok(())
}

pub(crate) fn check_message(message: &Value, depth: usize) -> serde_json::Result<()> {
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
