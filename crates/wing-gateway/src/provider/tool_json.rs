use serde_json::{Number, Value};

use crate::boundary::{
    Document,
    json::{
        DecodeError, dispose, history_is_utf8, history_key, history_text, literal_value,
        surrogate_key,
    },
};

// CPython 3.12's json.loads from parse_tool_args leaves 9,997 container frames including the root.
const ARGUMENT_CONTAINERS: usize = 9_997;

const TOOL_UTF8: &str =
    "Tool call arguments must be valid UTF-8. Replace lone surrogate characters.";

#[derive(Debug)]
pub(super) enum InvalidArguments {
    Depth,
    Integer,
}

impl InvalidArguments {
    pub(super) fn detail(&self) -> &'static str {
        match self {
            Self::Depth => "maximum recursion depth exceeded while decoding tool arguments",
            Self::Integer => "tool arguments integer exceeds Python's decimal conversion limit",
        }
    }
}

pub(super) fn validate_embedded_input(raw: &str) -> Result<(), &'static str> {
    // The input is inside a response object and its tool block (sync replies also wrap a list).
    history_text(raw.as_bytes(), ARGUMENT_CONTAINERS - 2)
        .map(|_| ())
        .map_err(|_| "invalid upstream tool input")
}

pub(super) fn parse(raw: &str) -> Result<(Document, Option<String>), InvalidArguments> {
    if raw.trim().is_empty() {
        return Ok((Document::new(), None));
    }
    if raw.starts_with('\u{feff}') {
        return Ok(invalid(format!(
            "Invalid JSON in tool call arguments. Arguments received:\n{raw}"
        )));
    }
    match history_text(raw.as_bytes(), ARGUMENT_CONTAINERS) {
        Err(DecodeError::DepthLimit) => return Err(InvalidArguments::Depth),
        Err(DecodeError::IntegerLimit) => return Err(InvalidArguments::Integer),
        Err(_) => {
            let error = serde_json::from_str::<&serde_json::value::RawValue>(raw)
                .err()
                .map_or_else(
                    || "invalid JSON syntax".to_owned(),
                    |error| error.to_string(),
                );
            return Ok(invalid(format!(
                "Invalid JSON in tool call arguments: {error}. Arguments received:\n{raw}"
            )));
        }
        Ok(_) => (),
    }
    let raw = raw.trim_start_matches([' ', '\t', '\r', '\n']);
    if !raw.starts_with('{') {
        return Ok(invalid(format!(
            "Tool call arguments must be a JSON object. Arguments received:\n{raw}"
        )));
    }
    let fields = decode_object(raw);
    if !history_is_utf8(&fields) {
        dispose(Value::Object(fields));
        return Ok(invalid(TOOL_UTF8.into()));
    }
    Ok((fields, None))
}

fn invalid(message: String) -> (Document, Option<String>) {
    (Document::new(), Some(message))
}

// history_text validates the complete grammar before any values are constructed.
fn decode_object(mut raw: &str) -> Document {
    let mut stack = Vec::new();
    while let Some(&first) = raw.as_bytes().first() {
        let (value, length) = match first {
            b'{' => {
                stack.push(Frame::Object(Document::new(), None));
                raw = &raw[1..];
                continue;
            }
            b'[' => {
                stack.push(Frame::Array(Vec::new()));
                raw = &raw[1..];
                continue;
            }
            b']' | b'}' => match stack.pop().expect("validated container") {
                Frame::Object(fields, _) if stack.is_empty() => return fields,
                Frame::Object(fields, _) => (Value::Object(fields), 1),
                Frame::Array(items) => (Value::Array(items), 1),
            },
            b',' | b':' | b' ' | b'\t' | b'\r' | b'\n' => {
                raw = &raw[1..];
                continue;
            }
            b'"' => {
                let length = quoted_length(raw.as_bytes());
                let token = &raw[..length];
                let text = serde_json::from_str::<String>(token);
                if let Some(Frame::Object(_, key @ None)) = stack.last_mut() {
                    *key = Some(text.map_or_else(|_| surrogate_key(token), history_key));
                    raw = &raw[length..];
                    continue;
                }
                (
                    text.map_or_else(|_| literal_value(token), Value::String),
                    length,
                )
            }
            _ => {
                let length = raw
                    .find([' ', '\t', '\r', '\n', ',', ']', '}'])
                    .unwrap_or(raw.len());
                (scalar(&raw[..length]), length)
            }
        };
        match stack.last_mut().expect("validated object root") {
            Frame::Array(items) => items.push(value),
            Frame::Object(fields, key) => {
                if let Some(previous) =
                    fields.insert(key.take().expect("validated object key"), value)
                {
                    dispose(previous);
                }
            }
        }
        raw = &raw[length..];
    }
    unreachable!("validated object closes")
}

enum Frame {
    Object(Document, Option<String>),
    Array(Vec<Value>),
}

fn quoted_length(bytes: &[u8]) -> usize {
    let mut cursor = 1;
    loop {
        cursor += memchr::memchr2(b'"', b'\\', &bytes[cursor..]).expect("validated string");
        if bytes[cursor] == b'"' {
            return cursor + 1;
        }
        cursor += 2;
    }
}

fn scalar(raw: &str) -> Value {
    match raw {
        "null" => Value::Null,
        "true" => true.into(),
        "false" => false.into(),
        "NaN" | "Infinity" | "-Infinity" => literal_value(raw),
        _ if raw.contains(['.', 'e', 'E']) => {
            let float = raw.parse::<f64>().expect("validated number");
            Number::from_f64(float).map_or_else(
                || {
                    literal_value(if float.is_sign_negative() {
                        "-Infinity"
                    } else {
                        "Infinity"
                    })
                },
                Value::Number,
            )
        }
        _ => raw
            .parse::<u64>()
            .map(Value::from)
            .or_else(|_| raw.parse::<i64>().map(Value::from))
            .unwrap_or_else(|_| literal_value(raw)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::boundary::{
        json::{DocumentDebug, copy_document, document_text, history_literal},
        model::ToolCall,
    };
    use serde_json::ser::CompactFormatter;

    #[test]
    fn generated_arguments_are_stack_safe_and_keep_number_and_object_identity() {
        std::thread::Builder::new().stack_size(512 * 1024).spawn(|| {
            let marker = literal_value("18446744073709551617");
            let spelling = serde_json::to_string(marker.as_object().unwrap()).unwrap();
            let raw = format!(r#"{{"tree":{}18446744073709551617{},"actual":{spelling},"string":"18446744073709551617","utf8":"\ud83d\ude00","replaced":"\ud800","replaced":true}}"#,
                "[{\"k\":".repeat(4_000), "}]".repeat(4_000));
            let (arguments, error) = parse(&raw).unwrap();
            assert!(error.is_none());
            let call = ToolCall { id: "deep".into(), name: "test".into(), arguments, arguments_error: None };
            let copy = call.clone();
            let mut value = &copy.arguments["tree"];
            for _ in 0..4_000 { value = &value[0]["k"]; }
            assert_eq!(history_literal(value), Some("18446744073709551617"));
            assert!(history_literal(&copy.arguments["actual"]).is_none());
            assert_eq!(copy.arguments["string"], "18446744073709551617");
            assert_eq!(copy.arguments["utf8"], "😀");
            assert_eq!(copy.arguments["replaced"], true);
            assert!(format!("{copy:?}").contains("18446744073709551617"));
            let owned: crate::boundary::json::OwnedDocument = copy_document(&copy.arguments).into();
            let text = document_text(&owned, CompactFormatter);
            assert!(text.contains(&format!(r#""actual":{spelling}"#)));
            assert_eq!(format!("{:?}", DocumentDebug(&owned)), text);
        }).unwrap().join().unwrap();
    }

    #[test]
    fn malformed_inputs_differ_from_python_integer_and_recursion_failures() {
        for raw in [
            "{\"a\":1,}",
            "[]",
            "{\"value\":01}",
            "{\"a\":true} x",
            "{\"\u{0}\":5}",
            r#"{"\ud800":true}"#,
            r#"{"last":"\ud800"}"#,
        ] {
            let (arguments, error) = parse(raw).unwrap();
            assert!(arguments.is_empty() && error.is_some(), "{raw:?}");
        }
        assert!(matches!(
            parse(&format!("{{\"value\":{}}}", "9".repeat(4_301))),
            Err(InvalidArguments::Integer)
        ));
        assert!(matches!(
            parse(&format!(
                "{{\"value\":{}0{}}}",
                "[".repeat(40_000),
                "]".repeat(40_000)
            )),
            Err(InvalidArguments::Depth)
        ));
        let (args, error) =
            parse(r#"{"integer":-18446744073709551617,"finite":1.25,"large":1e999,"nan":NaN}"#)
                .unwrap();
        assert!(error.is_none());
        assert_eq!(
            history_literal(&args["integer"]),
            Some("-18446744073709551617")
        );
        assert_eq!(args["finite"], 1.25);
        assert_eq!(history_literal(&args["large"]), Some("Infinity"));
        assert_eq!(history_literal(&args["nan"]), Some("NaN"));
    }
}
