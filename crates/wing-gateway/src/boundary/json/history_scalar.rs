use std::sync::LazyLock;

use serde::{Serialize, Serializer, ser::SerializeStruct};
use serde_json::{Value, value::RawValue};

use crate::boundary::Document;

static PREFIX: LazyLock<String> = LazyLock::new(|| format!("\0history-{}:", uuid::Uuid::new_v4()));

pub(crate) fn literal_value(text: &str) -> Value {
    Value::Object(Document::from_iter([(
        format!("{}scalar", *PREFIX),
        text.into(),
    )]))
}

pub(crate) fn history_literal(value: &Value) -> Option<&str> {
    let fields = value.as_object().filter(|fields| fields.len() == 1)?;
    let (key, value) = fields.iter().next()?;
    let raw = value.as_str()?;
    let private = private_key(key)?;
    (private == "scalar" && (nonfinite(raw) || scalar_literal(raw))).then_some(raw)
}

fn scalar_literal(raw: &str) -> bool {
    let scalar = raw.starts_with('"')
        || raw
            .strip_prefix('-')
            .unwrap_or(raw)
            .bytes()
            .all(|byte| byte.is_ascii_digit());
    scalar && serde_json::from_str::<&RawValue>(raw).is_ok()
}

fn private_key(key: &str) -> Option<&str> {
    if !key.starts_with('\0') {
        return None;
    }
    key.strip_prefix(PREFIX.as_str())
}

pub(crate) fn history_key(key: String) -> String {
    // Preserve all actual keys, including a key matching an internal representation.
    if private_key(&key).is_some() {
        format!("{}literal:{key}", *PREFIX)
    } else {
        key
    }
}

pub(crate) fn surrogate_key(raw: &str) -> String {
    format!("{}key:{raw}", *PREFIX)
}

pub(crate) fn logical_key(key: &str) -> &str {
    private_key(key)
        .and_then(|key| key.strip_prefix("literal:"))
        .unwrap_or(key)
}

pub(crate) fn surrogate_key_literal(key: &str) -> Option<&str> {
    private_key(key)?
        .strip_prefix("key:")
        .filter(|raw| raw.starts_with('"') && scalar_literal(raw))
}

pub(crate) fn nonfinite(literal: &str) -> bool {
    matches!(literal, "NaN" | "Infinity" | "-Infinity")
}

pub(super) fn serialize_fragment<S: Serializer>(
    text: &str,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    if let Ok(raw) = serde_json::from_str::<&RawValue>(text) {
        return raw.serialize(serializer);
    }
    // Python JSON writes non-finite literals. The fragment was produced by the history writer.
    const RAW: &str = "$serde_json::private::RawValue";
    let mut value = serializer.serialize_struct(RAW, 1)?;
    value.serialize_field(RAW, text)?;
    value.end()
}
