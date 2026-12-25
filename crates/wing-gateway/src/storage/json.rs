use serde_json::{Value, value::RawValue};

use crate::boundary::{
    Document, ErrorKind, GatewayError, Result,
    json::{dispose, document_containers_within},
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
pub(super) const TRACE_DEPTH: usize = 9_997;
const WRITE_DEPTH: usize = 9_997;

pub(super) fn check_history_depth(document: &Document) -> Result<()> {
    check_document_depth(document, WRITE_DEPTH)
}

pub(crate) fn current_fork_readable(document: &Document) -> bool {
    check_document_depth(document, CURRENT_FORK_DEPTH).is_ok()
}

fn check_document_depth(document: &Document, limit: usize) -> Result<()> {
    document_containers_within(document, limit)
        .then_some(())
        .ok_or_else(too_deep)
}

pub(super) fn decode_history(bytes: &[u8], depth: usize) -> Result<Option<HistoryRecord>> {
    if memchr::memmem::find(bytes, b"compact_done").is_some() {
        match token_count::decode_report(bytes, |raw| decode_value(raw, depth - 1)) {
            Ok(Some(report)) => return Ok(Some(report)),
            Ok(None) => (),
            Err(_) => return Ok(None),
        }
    }
    match decode_at(bytes, depth) {
        Ok(record) => Ok(record.map(HistoryRecord::from)),
        Err(error) if error.kind == ErrorKind::HistoryTooLarge => Ok(None),
        Err(error) => Err(error),
    }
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
    Builder::default().decode(raw.get().as_bytes(), depth)
}

#[derive(Default)]
struct Builder {
    stack: Vec<Frame>,
    root: Option<Value>,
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
    fn decode(mut self, mut bytes: &[u8], depth: usize) -> Result<Value> {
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
                    let text =
                        serde_json::from_slice::<String>(&bytes[..length]).map_err(scalar_error)?;
                    if let Some(Frame::Object(_, key @ None)) = self.stack.last_mut() {
                        *key = Some(text);
                    } else {
                        self.attach(Value::String(text));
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
                    let value = serde_json::from_slice(&bytes[..length]).map_err(scalar_error)?;
                    self.attach(value);
                    &bytes[length..]
                }
            };
        }
        Ok(self.root.take().expect("validated JSON root"))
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
        let scalar = format!("{{\"key\":{deep},\"tail\":1e999}}");
        assert_eq!(
            decode_history(scalar.as_bytes(), REPLAY_DEPTH)
                .unwrap_err()
                .kind,
            ErrorKind::Unavailable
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
