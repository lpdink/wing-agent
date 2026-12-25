use serde::{Serialize, Serializer, ser::SerializeMap};
use serde_json::{Value, ser::CompactFormatter, value::RawValue};

use crate::boundary::{
    Document, ErrorKind, GatewayError, Result,
    json::{
        JsonValue, OwnedDocument, dispose, document_containers_within, document_text, history_key,
        history_literal, history_text, literal_value, logical_key, surrogate_key,
    },
    storage::HistoryRecord,
};
use crate::provider::token_count;

const AUX_DOCUMENT_DEPTH: usize = 1000;
// Root included, measured at Python's cold list and session resume entry points.
const METADATA_DEPTH: usize = 9_994;
const ARCHIVE_METADATA_DEPTH: usize = 9_992;
const PENDING_DEPTH: usize = 9_986;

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
        let Some(row) = decode_tree(bytes, depth)? else {
            return Ok(None);
        };
        row
    };
    if !token_count::restore_history_report(&mut row) {
        return Ok(None);
    }
    Ok(Some(row))
}

fn decode_tree(bytes: &[u8], depth: usize) -> Result<Option<OwnedDocument>> {
    let Ok(text) = history_text(bytes, depth) else {
        return Ok(None);
    };
    build_object(&text, depth)
}

fn build_object(text: &str, depth: usize) -> Result<Option<OwnedDocument>> {
    if !text.trim_start().starts_with('{') {
        return Ok(None);
    }
    let (Value::Object(fields), source_depth) =
        Builder::default().decode(text.as_bytes(), depth, true)?
    else {
        unreachable!("validated JSON object");
    };
    Ok(Some(OwnedDocument::from_history(fields, source_depth)))
}

fn decode_text_file(bytes: &[u8], depth: usize) -> Result<Option<OwnedDocument>> {
    match storage_text(bytes, depth) {
        Some(text) => build_object(&text, depth),
        None => Ok(None),
    }
}

fn storage_text(bytes: &[u8], depth: usize) -> Option<std::borrow::Cow<'_, str>> {
    str::from_utf8(bytes).ok()?;
    if bytes.starts_with(b"\xef\xbb\xbf") {
        return None;
    }
    history_text(bytes, depth).ok()
}

pub(super) fn valid_cutback_document(bytes: &[u8], pending: bool) -> bool {
    let depth = if pending {
        PENDING_DEPTH
    } else {
        METADATA_DEPTH
    };
    storage_text(bytes, depth).is_some_and(|text| text.trim_start().starts_with('{'))
}

pub(super) fn decode_metadata(bytes: &[u8], archive_projection: bool) -> Result<Option<Document>> {
    let depth = if archive_projection {
        ARCHIVE_METADATA_DEPTH
    } else {
        METADATA_DEPTH
    };
    Ok(decode_text_file(bytes, depth)?.and_then(|tree| metadata_fields(&tree)))
}

pub(super) fn metadata_fields(tree: &Document) -> Option<Document> {
    let mut fields = Document::new();
    for (key, value) in tree {
        let value = match key.as_str() {
            "tags" | "tools" if !value.is_null() => {
                let values = value
                    .as_array()?
                    .iter()
                    .map(|item| item.as_str().map(Value::from));
                Value::Array(values.collect::<Option<Vec<_>>>()?)
            }
            "creation" if !value.is_null() => Value::Object(checked_flat_fields(
                object(value)?,
                &["created_at", "workspace", "template_name", "model_id"],
            )?),
            "usage" if !value.is_null() => Value::Object(checked_flat_fields(
                object(value)?,
                &[
                    "user_messages",
                    "human_messages",
                    "llm_calls",
                    "tool_calls",
                    "turns",
                    "prompt_tokens",
                    "completion_tokens",
                    "cached_tokens",
                    "llm_time_ms",
                    "tool_time_ms",
                ],
            )?),
            "tag_meta" if let Some(tags) = object(value) => Value::Object(
                tags.iter()
                    .filter_map(|(tag, value)| {
                        let entry = object(value)?;
                        if entry
                            .get("added_at")
                            .is_some_and(|value| !value.is_null() && !value.is_string())
                        {
                            return None;
                        }
                        Some((
                            logical_key(tag).to_owned(),
                            Value::Object(flat_fields(entry)),
                        ))
                    })
                    .collect(),
            ),
            "session_name"
            | "workspace"
            | "last_interaction"
            | "forked_from"
            | "parent_session_id"
            | "template_name"
            | "model_id"
            | "model_name"
            | "provider_name"
            | "system_prompt"
            | "append_system_prompt"
            | "thinking"
            | "reasoning_effort"
            | "yolo"
            | "max_turns"
            | "last_turn_end"
            | "last_turn_subtype" => scalar(value)?,
            _ => match scalar(value) {
                Some(value) => value,
                None => continue,
            },
        };
        fields.insert(logical_key(key).to_owned(), value);
    }
    Some(fields)
}

fn checked_flat_fields(fields: &Document, typed: &[&str]) -> Option<Document> {
    let projected = flat_fields(fields);
    typed
        .iter()
        .all(|key| !fields.contains_key(*key) || projected.contains_key(*key))
        .then_some(projected)
}

fn flat_fields(fields: &Document) -> Document {
    fields
        .iter()
        .filter_map(|(key, value)| Some((logical_key(key).to_owned(), scalar(value)?)))
        .collect()
}

fn scalar(value: &Value) -> Option<Value> {
    if let Some(raw) = history_literal(value) {
        serde_json::from_str(raw).ok()
    } else {
        (!value.is_array() && !value.is_object()).then(|| value.clone())
    }
}

fn object(value: &Value) -> Option<&Document> {
    value
        .as_object()
        .filter(|_| history_literal(value).is_none())
}

pub(super) fn decode_pending(bytes: &[u8]) -> Result<Option<Document>> {
    let Some(tree) = decode_text_file(bytes, PENDING_DEPTH)? else {
        return Ok(None);
    };
    let fields = project_pending(&tree, |value| {
        history_literal(value)
            .map(literal_value)
            .or_else(|| scalar(value))
    });
    // The exact-count decoder sees a shallow projection of an already validated file.
    Ok(token_count::decode_pending(document_text(&fields, CompactFormatter).as_bytes()).ok())
}

pub(super) fn memory_pending(fields: &Document) -> Document {
    project_pending(fields, |value| {
        token_count::TokenCount::from_value(value).map(token_count::TokenCount::into_value)
    })
}

fn project_pending(tree: &Document, count: impl Fn(&Value) -> Option<Value>) -> Document {
    tree.iter()
        .filter_map(|(key, value)| {
            let projected = match (key.as_str(), object(value)) {
                ("usage", Some(usage)) => Value::Object(
                    usage
                        .iter()
                        .filter_map(|(key, value)| {
                            let value = if token_count::USAGE_KEYS.contains(&key.as_str()) {
                                count(value).unwrap_or(Value::Null)
                            } else {
                                scalar(value)?
                            };
                            Some((logical_key(key).to_owned(), value))
                        })
                        .collect(),
                ),
                ("usage" | "compact_content" | "start_uuid" | "end_uuid" | "timestamp", _) => {
                    scalar(value).unwrap_or_else(|| false.into())
                }
                ("discarded", _) => scalar(value).unwrap_or_else(|| true.into()),
                _ => scalar(value)?,
            };
            Some((logical_key(key).to_owned(), projected))
        })
        .collect()
}

pub(super) fn encode_pending(fields: &Document) -> Result<Vec<u8>> {
    check_history_depth(fields)?;
    let bytes = if document_containers_within(fields, 3) {
        serde_json::to_vec(&token_count::Pending(fields))
    } else {
        serde_json::to_vec(&PendingJson(fields, false))
    };
    bytes.map_err(|_| super::disk::invalid("cannot encode storage JSON object"))
}

struct PendingJson<'a>(&'a Document, bool);

impl Serialize for PendingJson<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(Some(self.0.len()))?;
        for (key, value) in self.0 {
            if self.1 && token_count::USAGE_KEYS.contains(&key.as_str()) {
                token_count::serialize_field(&mut map, key, value)?;
            } else if !self.1
                && key == "usage"
                && let Some(usage) = value.as_object()
            {
                map.serialize_entry(key, &PendingJson(usage, true))?;
            } else {
                map.serialize_entry(key, &JsonValue(value, CompactFormatter))?;
            }
        }
        map.end()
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
    fn cold_small_stack_projects_deep_storage_and_rejects_damaged_files() {
        std::thread::Builder::new()
            .stack_size(128 * 1024)
            .spawn(|| {
                let directory = tempfile::tempdir().unwrap();
                let metadata_path = directory.path().join("metadata.json");
                let pending_path = directory.path().join("pending_compact.json");
                let deep = |depth| format!("{}0{}", "[".repeat(depth), "]".repeat(depth));
                let metadata = format!(r#"{{"creation":{{"created_at":"2024-01-01T00:00:00","future":{}}},"session_name":"deep"}}"#, deep(9992));
                let pending = format!(r#"{{"compact_content":"retained","future":{},"usage":{{"prompt_tokens":18446744073709551617,"extra":{}}}}}"#, deep(9985), deep(130));
                std::fs::write(&metadata_path, &metadata).unwrap();
                std::fs::write(&pending_path, &pending).unwrap();
                let read = super::super::disk::read_metadata(&metadata_path).unwrap().unwrap();
                assert_eq!(read["creation"]["created_at"], "2024-01-01T00:00:00");
                assert_eq!(read["session_name"], "deep");
                let read = super::super::disk::read_aux(&pending_path, true, false).unwrap().unwrap();
                assert_eq!(read["compact_content"], "retained");
                assert_eq!(
                    token_count::TokenCount::from_value(&read["usage"]["prompt_tokens"]),
                    token_count::TokenCount::integer("18446744073709551617")
                );
                assert_eq!(std::fs::read(&metadata_path).unwrap(), metadata.as_bytes());
                assert_eq!(std::fs::read(&pending_path).unwrap(), pending.as_bytes());
                assert!(valid_cutback_document(pending.as_bytes(), true));
                let archived = format!(r#"{{"session_name":"archive","extra":{}}}"#, deep(9992));
                assert!(decode_metadata(archived.as_bytes(), false).unwrap().is_some());
                assert!(decode_metadata(archived.as_bytes(), true).unwrap().is_none());
                let boundary = format!(r#"{{"extra":{}}}"#, deep(9986));
                assert!(!valid_cutback_document(boundary.as_bytes(), true));
                assert!(valid_cutback_document(boundary.as_bytes(), false));

                let unsupported = format!(r#"{{"future":{}}}"#, deep(40_000));
                std::fs::write(&metadata_path, &unsupported).unwrap();
                assert!(super::super::disk::read_metadata(&metadata_path).unwrap().unwrap().is_empty());
                assert_eq!(std::fs::read(&metadata_path).unwrap(), unsupported.as_bytes());
                std::fs::write(&pending_path, &unsupported).unwrap();
                assert!(super::super::disk::read_aux(&pending_path, true, false).unwrap().is_none());
                assert!(!pending_path.exists());
                assert!(!valid_cutback_document(unsupported.as_bytes(), false));
                for invalid in [
                    format!(r#"{{"session_name":"written","tools":[{}]}}"#, deep(130)),
                    format!(r#"{{"session_name":"written","usage":{{"turns":{}}}}}"#, deep(130)),
                ] {
                    std::fs::write(&metadata_path, &invalid).unwrap();
                    assert!(super::super::disk::read_metadata(&metadata_path).unwrap().unwrap().is_empty());
                    assert_eq!(std::fs::read(&metadata_path).unwrap(), invalid.as_bytes());
                }
                let malformed = format!(r#"{{"extra":{},"usage":[0,]}}"#, deep(130));
                assert!(decode_pending(malformed.as_bytes()).unwrap().is_none());
                assert!(decode_pending(br#"{"usage":{"prompt_tokens":{"$wing::compact_token_count":"7"}}}"#).unwrap().is_none());
            })
            .unwrap()
            .join()
            .unwrap();
    }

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
