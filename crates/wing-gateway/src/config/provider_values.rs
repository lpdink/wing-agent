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
        || (!negative && key == "max_retries")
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

pub(crate) struct ProviderNumbers<'a> {
    pub fields: &'a Document,
    pub keys: &'a [&'static str],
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
                keys: &[
                    "max_connections",
                    "image_max_bytes",
                    "max_tokens",
                    "max_retries",
                ],
            }
            .serialize(serializer),
            None => self.0.serialize(serializer),
        }
    }
}
