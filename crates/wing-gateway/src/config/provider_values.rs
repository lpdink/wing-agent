use std::collections::HashSet;

use serde::{Serialize, Serializer, ser::SerializeMap};
use serde_json::{Value, json, value::RawValue};

use crate::boundary::Document;

pub(super) fn is_wide_field(key: &str) -> bool {
    matches!(
        key,
        "max_connections" | "image_max_bytes" | "max_tokens" | "max_retries"
    )
}

pub(super) fn oversized_literal(key: &str, input: &str) -> Option<String> {
    if !is_wide_field(key) {
        return None;
    }
    let text = input.trim();
    let (whole, fraction) = text.split_once('.').unwrap_or((text, "0"));
    if fraction.is_empty() || !fraction.bytes().all(|byte| byte == b'0') {
        return None;
    }
    let digits = whole.strip_prefix(['+', '-']).unwrap_or(whole);
    if !digits
        .split('_')
        .all(|group| !group.is_empty() && group.bytes().all(|byte| byte.is_ascii_digit()))
    {
        return None;
    }
    let digits = digits.replace('_', "");
    let digits = digits.trim_start_matches('0');
    let negative = whole.starts_with('-');
    if digits.is_empty()
        || digits.len() > crate::provider::token_count::MAX_DIGITS
        || (negative && !matches!(key, "max_tokens" | "max_retries"))
    {
        return None;
    }
    let canonical = if negative {
        format!("-{digits}")
    } else {
        digits.to_owned()
    };
    (canonical.parse::<i64>().is_err() && canonical.parse::<u64>().is_err()).then_some(canonical)
}

// Only catalog integer nodes can construct this representation from configuration input.
const WIDE_INTEGER: &str = "$wing::provider_integer";

pub(super) fn encode_wide(literal: String) -> Value {
    json!({WIDE_INTEGER: literal})
}

pub(crate) fn wide_literal(value: &Value) -> Option<&str> {
    value.get(WIDE_INTEGER)?.as_str()
}

pub(crate) fn wide_positive(value: &Value) -> bool {
    wide_literal(value).is_some_and(|text| !text.starts_with('-'))
}

const NONFINITE_DELAY: &str = "$wing::nonfinite_retry_delay";

pub(super) fn encode_delay(literal: &str) -> Option<Value> {
    let value = yaml_delay(literal)?;
    Some(json!({NONFINITE_DELAY: delay_literal(value)}))
}

pub(super) fn yaml_delay(literal: &str) -> Option<f64> {
    match literal {
        ".inf" => Some(f64::INFINITY),
        "-.inf" => Some(f64::NEG_INFINITY),
        ".nan" => Some(f64::NAN),
        _ => None,
    }
}

pub(super) fn delay_literal(value: f64) -> &'static str {
    if value.is_nan() {
        ".nan"
    } else if value.is_sign_negative() {
        "-.inf"
    } else {
        ".inf"
    }
}

pub(super) fn parse_delay(value: &str) -> Option<f64> {
    let value = value.trim();
    let bytes = value.as_bytes();
    if value.match_indices('_').any(|(index, _)| {
        index == 0
            || !bytes[index - 1].is_ascii_digit()
            || !bytes.get(index + 1).is_some_and(u8::is_ascii_digit)
    }) {
        return None;
    }
    value.replace('_', "").parse().ok()
}

pub(crate) fn retry_delay(value: &Value) -> Option<f64> {
    value
        .as_f64()
        .or_else(|| {
            wide_literal(value)?
                .parse::<f64>()
                .ok()
                .filter(|value| value.is_finite())
        })
        .or_else(|| yaml_delay(value.get(NONFINITE_DELAY)?.as_str()?))
}

pub(crate) struct ProviderNumbers<'a> {
    pub fields: &'a Document,
    pub keys: &'a [&'static str],
    pub extensions: Option<&'a HashSet<String>>,
}

impl Serialize for ProviderNumbers<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(Some(self.fields.len()))?;
        for (key, value) in self.fields {
            if self.keys.contains(&key.as_str())
                && let Some(raw) = wide_literal(value)
            {
                let raw =
                    RawValue::from_string(raw.to_owned()).map_err(serde::ser::Error::custom)?;
                map.serialize_entry(key, &raw)?;
            } else if self.keys.contains(&"max_retry_delay")
                && key == "max_retry_delay"
                && value.get(NONFINITE_DELAY).is_some()
            {
                map.serialize_entry(key, &Value::Null)?;
            } else if self.extensions.is_some_and(|keys| keys.contains(key)) {
                if key == "thinking"
                    && let Some(thinking) = value.as_object()
                {
                    map.serialize_entry(key, &super::extension::WireThinking(thinking))?;
                } else {
                    map.serialize_entry(key, &super::extension::WireValue(value))?;
                }
            } else {
                map.serialize_entry(
                    key,
                    &crate::boundary::json::JsonValue(value, serde_json::ser::CompactFormatter),
                )?;
            }
        }
        map.end()
    }
}

pub(super) struct SettingsValues<'a>(pub &'a Value);

impl Serialize for SettingsValues<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let Some(values) = self.0.as_object() else {
            return self.0.serialize(serializer);
        };
        let mut map = serializer.serialize_map(Some(values.len()))?;
        for (key, value) in values {
            if key == "providers"
                && let Some(providers) = value.as_array()
            {
                let numbers: Vec<_> = providers.iter().map(SettingsProvider).collect();
                map.serialize_entry(key, &numbers)?;
                continue;
            }
            map.serialize_entry(key, value)?;
        }
        map.end()
    }
}

struct SettingsProvider<'a>(&'a Value);

impl Serialize for SettingsProvider<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self.0.as_object() {
            Some(fields) => ProviderNumbers {
                fields,
                extensions: None,
                keys: &[
                    "max_connections",
                    "image_max_bytes",
                    "max_tokens",
                    "max_retries",
                    "max_retry_delay",
                ],
            }
            .serialize(serializer),
            None => self.0.serialize(serializer),
        }
    }
}
