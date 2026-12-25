use serde_json::{Value, value::RawValue};

use crate::boundary::{
    Document, ErrorKind, GatewayError, Result,
    json::{
        dispose, document_containers_within, history_key, history_text, literal_value,
        surrogate_key,
    },
    storage::HistoryRecord,
};
use crate::provider::token_count;

const AUX_DOCUMENT_DEPTH: usize = 1000;

fn too_deep() -> GatewayError {
    GatewayError::new(
        ErrorKind::HistoryTooLarge,
        "storage JSON exceeds the nesting limit",
    )
}

pub(super) fn check_depth(document: &Document) -> Result<()> {
    check_document_depth(document, AUX_DOCUMENT_DEPTH)
}

// Root included. These are the remaining CPython 3.12.13 _json frames at the measured entry points.
pub(super) const REPLAY_DEPTH: usize = 9_989;
const CURRENT_FORK_DEPTH: usize = 9_987;
pub(super) const TITLE_DEPTH: usize = 9_991;
pub(super) const CATALOG_DEPTH: usize = 9_992;
pub(super) const TRACE_DEPTH: usize = 9_997;
const WRITE_DEPTH: usize = 9_997;

pub(super) fn check_history_depth(document: &Document) -> Result<()> {
    check_document_depth(document, WRITE_DEPTH)
}

pub(crate) fn current_fork_readable(document: &HistoryRecord) -> bool {
    document.source_depth().map_or_else(
        || check_document_depth(document, CURRENT_FORK_DEPTH).is_ok(),
        |depth| depth <= CURRENT_FORK_DEPTH,
    )
}

fn check_document_depth(document: &Document, limit: usize) -> Result<()> {
    document_containers_within(document, limit)
        .then_some(())
        .ok_or_else(too_deep)
}

pub(super) fn decode_history(bytes: &[u8], depth: usize) -> Result<Option<HistoryRecord>> {
    fn ordinary(value: &Value) -> bool {
        match value {
            Value::Number(number) => !number.is_f64(),
            Value::Object(fields) => fields.values().all(ordinary),
            Value::Array(items) => items.iter().all(ordinary),
            _ => true,
        }
    }
    let mut row = if memchr::memmem::find(bytes, br"\u0000").is_none()
        && let Ok(row) = serde_json::from_slice::<Document>(bytes)
        && row.values().all(ordinary)
    {
        HistoryRecord::from(row)
    } else {
        let Ok(text) = history_text(bytes, depth) else {
            return Ok(None);
        };
        if !text.trim_start().starts_with('{') {
            return Ok(None);
        }
        let (Value::Object(fields), source_depth) =
            Builder::default().decode(text.as_bytes(), depth, true)?
        else {
            unreachable!("validated history object");
        };
        HistoryRecord::from_history(fields, source_depth)
    };
    if !token_count::restore_history_report(&mut row) {
        return Ok(None);
    }
    Ok(Some(row))
}

pub(super) fn decode(bytes: &[u8]) -> Result<Option<Document>> {
    decode_at(bytes, AUX_DOCUMENT_DEPTH)
}

fn decode_at(bytes: &[u8], depth: usize) -> Result<Option<Document>> {
    if let Ok(object) = serde_json::from_slice(bytes) {
        return Ok(Some(object));
    }
    let Ok(raw) = serde_json::from_slice::<&RawValue>(bytes) else {
        return Ok(None);
    };
    if !raw.get().starts_with('{') {
        return Ok(None);
    }
    match decode_value(raw, depth)? {
        Value::Object(object) => Ok(Some(object)),
        _ => unreachable!("validated JSON object"),
    }
}

fn decode_value(raw: &RawValue, depth: usize) -> Result<Value> {
    if let Ok(value) = serde_json::from_str(raw.get()) {
        return Ok(value);
    }
    Builder::default()
        .decode(raw.get().as_bytes(), depth, false)
        .map(|(value, _)| value)
}

#[derive(Default)]
struct Builder {
    stack: Vec<Frame>,
    root: Option<Value>,
    deepest: usize,
}

enum Frame {
    Object(Document, Option<String>),
    Array(Vec<Value>),
}

impl Frame {
    fn into_value(self) -> Value {
        match self {
            Self::Object(fields, _) => Value::Object(fields),
            Self::Array(items) => Value::Array(items),
        }
    }
}

impl Drop for Builder {
    fn drop(&mut self) {
        for frame in self.stack.drain(..) {
            dispose(frame.into_value());
        }
        if let Some(root) = self.root.take() {
            dispose(root);
        }
    }
}

impl Builder {
    // RawValue validates the syntax iteratively before the fallback builds containers.
    fn decode(mut self, mut bytes: &[u8], depth: usize, history: bool) -> Result<(Value, usize)> {
        while let Some((&first, rest)) = bytes.split_first() {
            bytes = match first {
                b'{' | b'[' => {
                    if self.stack.len() == depth {
                        return Err(too_deep());
                    }
                    let frame = if first == b'{' {
                        Frame::Object(Document::new(), None)
                    } else {
                        Frame::Array(Vec::new())
                    };
                    self.stack.push(frame);
                    self.deepest = self.deepest.max(self.stack.len());
                    rest
                }
                b'}' | b']' => {
                    let value = self
                        .stack
                        .pop()
                        .expect("validated JSON container")
                        .into_value();
                    self.attach(value);
                    rest
                }
                b',' | b':' => rest,
                byte if byte.is_ascii_whitespace() => rest,
                b'"' => {
                    let length = string_end(rest) + 1;
                    let raw = &bytes[..length];
                    let parsed = serde_json::from_slice::<String>(raw);
                    let raw = || std::str::from_utf8(raw).expect("validated UTF-8");
                    if let Some(Frame::Object(_, key @ None)) = self.stack.last_mut() {
                        *key = Some(if history {
                            parsed.map_or_else(|_| surrogate_key(raw()), history_key)
                        } else {
                            parsed.map_err(scalar_error)?
                        });
                    } else {
                        let value = match parsed {
                            Ok(text) => Value::String(text),
                            Err(_) if history => literal_value(raw()),
                            Err(error) => return Err(scalar_error(error)),
                        };
                        self.attach(value);
                    }
                    &bytes[length..]
                }
                _ => {
                    let length = bytes
                        .iter()
                        .position(|&byte| {
                            byte.is_ascii_whitespace() || matches!(byte, b',' | b']' | b'}')
                        })
                        .unwrap_or(bytes.len());
                    let raw = &bytes[..length];
                    let value = if history {
                        history_scalar(std::str::from_utf8(raw).expect("validated UTF-8"))
                    } else {
                        serde_json::from_slice(raw).map_err(scalar_error)?
                    };
                    self.attach(value);
                    &bytes[length..]
                }
            };
        }
        Ok((self.root.take().expect("validated JSON root"), self.deepest))
    }

    fn attach(&mut self, value: Value) {
        match self.stack.last_mut() {
            Some(Frame::Array(values)) => values.push(value),
            Some(Frame::Object(values, key)) => {
                if let Some(replaced) =
                    values.insert(key.take().expect("validated JSON object key"), value)
                {
                    dispose(replaced);
                }
            }
            None => self.root = Some(value),
        }
    }
}

fn history_scalar(raw: &str) -> Value {
    match raw {
        "null" => Value::Null,
        "true" => true.into(),
        "false" => false.into(),
        "NaN" | "Infinity" | "-Infinity" => literal_value(raw),
        _ if raw
            .as_bytes()
            .iter()
            .any(|byte| matches!(byte, b'.' | b'e' | b'E')) =>
        {
            let float = raw.parse::<f64>().expect("validated JSON number");
            serde_json::Number::from_f64(float).map_or_else(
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

fn string_end(mut bytes: &[u8]) -> usize {
    let mut consumed = 0;
    loop {
        let end = memchr::memchr2(b'"', b'\\', bytes).expect("validated JSON string terminator");
        if bytes[end] == b'"' {
            return consumed + end + 1;
        }
        consumed += end + 2;
        bytes = &bytes[end + 2..];
    }
}

fn scalar_error(source: serde_json::Error) -> GatewayError {
    GatewayError {
        kind: ErrorKind::Unavailable,
        detail: "storage JSON scalar cannot be represented".into(),
        source: Some(source.into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn current_fork_retains_original_parse_depth_and_private_scalar_keys_do_not_collide() {
        let depth = 9987;
        let record = format!(
            "{{\"vendor\":{}true{},\"vendor\":true}}",
            "[".repeat(depth),
            "]".repeat(depth)
        );
        let record = decode_history(record.as_bytes(), REPLAY_DEPTH)
            .unwrap()
            .unwrap();
        assert_eq!(record["vendor"], true);
        assert!(!current_fork_readable(&record));
        assert!(!current_fork_readable(&record.clone()));

        let value = literal_value("18446744073709551617");
        let ordinary = Document::from_iter([("vendor".into(), value)]);
        let source = serde_json::to_vec(&ordinary).unwrap();
        let record = decode_history(&source, REPLAY_DEPTH).unwrap().unwrap();
        assert!(crate::boundary::json::history_literal(&record["vendor"]).is_none());
        assert_eq!(serde_json::to_vec(&record).unwrap(), source);
    }

    #[test]
    fn deep_duplicate_fields_and_scalar_errors_dispose_completed_subtrees() {
        let depth = 9986;
        let deep = format!("{}true{}", "[".repeat(depth), "]".repeat(depth));
        let duplicated = format!("{{\"key\":{deep},\"key\":true}}");
        let record = decode_history(duplicated.as_bytes(), REPLAY_DEPTH)
            .unwrap()
            .unwrap();
        assert_eq!(record["key"], true);
        let malformed = format!("{{\"key\":{deep},\"tail\":[}}}}");
        assert!(
            decode_history(malformed.as_bytes(), REPLAY_DEPTH)
                .unwrap()
                .is_none()
        );
        let scalar =
            format!("{{\"key\":{deep},\"wide\":18446744073709551617,\"over\":1e999,\"nan\":NaN}}");
        let record = decode_history(scalar.as_bytes(), REPLAY_DEPTH)
            .unwrap()
            .unwrap();
        let disk = String::from_utf8(
            super::super::disk::encode_history(std::slice::from_ref(&record)).unwrap(),
        )
        .unwrap();
        assert_eq!(disk, scalar.replace("1e999", "Infinity") + "\n");
        let http = serde_json::to_string(&record).unwrap();
        assert!(http.ends_with(",\"wide\":18446744073709551617,\"over\":null,\"nan\":null}"));
        let invalid = format!("{{\"key\":{deep},\"tail\":{}}}", "9".repeat(4301));
        assert!(
            decode_history(invalid.as_bytes(), REPLAY_DEPTH)
                .unwrap()
                .is_none()
        );
        let surrogate = format!(
            r#"{{"key":{deep},"surrogate":"\ud800","\u0000wing-history-scalar":"unchanged"}}"#
        );
        let record = decode_history(surrogate.as_bytes(), REPLAY_DEPTH)
            .unwrap()
            .unwrap();
        assert_eq!(serde_json::to_string(&record).unwrap(), surrogate);
        assert!(super::super::disk::encode_history(&[record]).is_err());
        let wide_over_depth = format!(
            r#"{{"role":"event","type":"compact_done","original_tokens":8,"compressed_tokens":7,"vendor":{}true{},"vendor":true}}"#,
            "[".repeat(40_000),
            "]".repeat(40_000)
        );
        assert!(
            decode_history(wide_over_depth.as_bytes(), REPLAY_DEPTH)
                .unwrap()
                .is_none()
        );
        let report = format!(
            r#"{{"role":"event","type":"compact_done","original_tokens":18446744073709551616,"compressed_tokens":1,"vendor":{deep}}}"#
        );
        let record = decode_history(report.as_bytes(), REPLAY_DEPTH)
            .unwrap()
            .unwrap();
        assert!(token_count::valid_receipt(&record));
        assert_eq!(
            String::from_utf8(super::super::disk::encode_history(&[record]).unwrap()).unwrap(),
            format!("{report}\n")
        );
    }
}
