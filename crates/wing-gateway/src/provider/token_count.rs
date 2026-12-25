use std::fmt;

use indexmap::IndexMap;
use num_bigint::BigInt;
use serde::{
    Serialize, Serializer,
    de::Error as _,
    ser::{SerializeMap, SerializeSeq},
};
use serde_json::{
    Value,
    ser::{CompactFormatter, Formatter},
    value::RawValue,
};

use crate::boundary::{Document, json::JsonValue};

pub(crate) const USAGE_KEYS: [&str; 3] = ["prompt_tokens", "completion_tokens", "cached_tokens"];
pub(crate) const RECEIPT_KEYS: [&str; 2] = ["original_tokens", "compressed_tokens"];
pub(crate) const MAX_DIGITS: usize = 4300;
const EXCESS: &str = "$wing::compact_token_count";

type Members<'a> = IndexMap<String, &'a RawValue>;

#[derive(Clone, Default, Eq, PartialEq)]
pub struct TokenCount(BigInt);

impl TokenCount {
    fn integer(raw: &str) -> Option<Self> {
        (raw.strip_prefix('-').unwrap_or(raw).len() <= MAX_DIGITS)
            .then(|| Self::decimal(raw))
            .flatten()
    }

    fn decimal(raw: &str) -> Option<Self> {
        let digits = raw.strip_prefix('-').unwrap_or(raw);
        if digits.is_empty()
            || !digits.bytes().all(|byte| byte.is_ascii_digit())
            || (digits.len() > 1 && digits.starts_with('0'))
        {
            return None;
        }
        raw.parse().ok().map(Self)
    }

    pub(super) fn fits_python_decimal(&self) -> bool {
        self.as_i64().is_some()
            || self.as_u64().is_some()
            || self.0.to_string().trim_start_matches('-').len() <= MAX_DIGITS
    }

    pub(super) fn from_provider(raw: &RawValue) -> Option<Self> {
        let raw = raw.get();
        match raw {
            "true" => return Some(1.into()),
            "false" => return Some(Self::default()),
            _ => (),
        }
        let text = raw
            .strip_prefix('"')
            .and_then(|s| s.strip_suffix('"'))
            .unwrap_or(raw);
        if let Some(count) = Self::integer(text) {
            return Some(count);
        }
        if !text.contains(['.', 'e', 'E']) {
            return None;
        }
        let value: f64 = text.parse().ok()?;
        (value.fract() == 0.0 && (i64::MIN as f64..-(i64::MIN as f64)).contains(&value))
            .then(|| Self(BigInt::from(value as i64)))
    }

    pub(crate) fn from_unsigned(value: u64) -> Self {
        Self(value.into())
    }

    pub(crate) fn as_u64(&self) -> Option<u64> {
        u64::try_from(&self.0).ok()
    }

    pub(crate) fn as_i64(&self) -> Option<i64> {
        i64::try_from(&self.0).ok()
    }

    pub(super) fn add(&self, other: &Self, cached: &Self) -> Self {
        Self(&self.0 + &other.0 + &cached.0)
    }

    pub(crate) fn into_value(self) -> Value {
        if let Some(value) = self.as_u64() {
            value.into()
        } else if let Some(value) = self.as_i64() {
            value.into()
        } else {
            Value::Object(Document::from_iter([(
                EXCESS.into(),
                self.0.to_string().into(),
            )]))
        }
    }

    pub(crate) fn storage_bytes(value: &Value) -> usize {
        value
            .get(EXCESS)
            .and_then(Value::as_str)
            .map_or(0, str::len)
    }

    pub(crate) fn from_value(value: &Value) -> Option<Self> {
        if let Some(value) = value.as_u64() {
            return Some(Self::from_unsigned(value));
        }
        if let Some(value) = value.as_i64() {
            return Some(Self(value.into()));
        }
        let object = value.as_object()?;
        if object.len() != 1 {
            return None;
        }
        Self::decimal(object.get(EXCESS)?.as_str()?)
    }
}

impl From<u64> for TokenCount {
    fn from(value: u64) -> Self {
        Self::from_unsigned(value)
    }
}

impl fmt::Debug for TokenCount {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self
            .as_u64()
            .map(i128::from)
            .or_else(|| self.as_i64().map(i128::from))
        {
            Some(value) => value.fmt(out),
            None => out.write_str("<wide token count>"),
        }
    }
}

pub(crate) fn valid_receipt(fields: &Document) -> bool {
    RECEIPT_KEYS
        .iter()
        .all(|key| fields.get(*key).and_then(TokenCount::from_value).is_some())
}

pub(crate) fn serialize_field<S: SerializeMap>(
    map: &mut S,
    key: &str,
    value: &Value,
) -> Result<(), S::Error> {
    serialize_field_with(map, key, value, CompactFormatter)
}

pub(crate) fn serialize_field_with<S: SerializeMap>(
    map: &mut S,
    key: &str,
    value: &Value,
    format: impl Formatter + Clone,
) -> Result<(), S::Error> {
    if let Some(fields) = value.as_object().filter(|fields| fields.len() == 1)
        && let Some(text) = fields.get(EXCESS).and_then(Value::as_str)
        && let Some(count) = TokenCount::decimal(text)
    {
        if !count.fits_python_decimal() {
            return Err(serde::ser::Error::custom(
                "token count exceeds Python's decimal conversion limit",
            ));
        }
        let raw = RawValue::from_string(text.to_owned()).map_err(serde::ser::Error::custom)?;
        return map.serialize_entry(key, &raw);
    }
    map.serialize_entry(key, &JsonValue(value, format))
}

pub(crate) struct CountFields<'a>(pub &'a Document, pub &'static [&'static str]);

impl Serialize for CountFields<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(Some(self.0.len()))?;
        for (key, value) in self.0 {
            if self.1.contains(&key.as_str()) {
                serialize_field(&mut map, key, value)?;
            } else {
                map.serialize_entry(key, value)?;
            }
        }
        map.end()
    }
}

pub(crate) fn is_report(fields: &Document) -> bool {
    fields.get("type").and_then(Value::as_str) == Some("compact_done")
}

pub(crate) struct Report<'a, F>(pub &'a Document, pub F);

impl<F: Formatter + Clone> Serialize for Report<'_, F> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let exact = is_report(self.0);
        let mut map = serializer.serialize_map(Some(self.0.len()))?;
        for (key, value) in self.0 {
            if exact && RECEIPT_KEYS.contains(&key.as_str()) {
                serialize_field_with(&mut map, key, value, self.1.clone())?;
            } else {
                map.serialize_entry(key, &JsonValue(value, self.1.clone()))?;
            }
        }
        map.end()
    }
}

pub(crate) struct Reports<'a, F>(pub &'a [Value], pub F);

impl<F: Formatter + Clone> Serialize for Reports<'_, F> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut sequence = serializer.serialize_seq(Some(self.0.len()))?;
        for item in self.0 {
            if let Some(fields) = item.as_object() {
                sequence.serialize_element(&Report(fields, self.1.clone()))?;
            } else {
                sequence.serialize_element(&JsonValue(item, self.1.clone()))?;
            }
        }
        sequence.end()
    }
}

pub(crate) struct Pending<'a>(pub &'a Document);

impl Serialize for Pending<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(Some(self.0.len()))?;
        for (key, value) in self.0 {
            if key == "usage"
                && let Some(usage) = value.as_object()
            {
                map.serialize_entry(key, &CountFields(usage, &USAGE_KEYS))?;
            } else {
                map.serialize_entry(key, value)?;
            }
        }
        map.end()
    }
}

fn restore_field(raw: &RawValue) -> serde_json::Result<Value> {
    TokenCount::integer(raw.get())
        .map(TokenCount::into_value)
        .ok_or_else(|| serde_json::Error::custom("invalid compaction token count"))
}

pub(crate) fn decode_report(
    bytes: &[u8],
    other: impl Fn(&RawValue) -> crate::boundary::Result<Value>,
) -> crate::boundary::Result<Option<crate::boundary::storage::HistoryRecord>> {
    let convert = |error: serde_json::Error| crate::boundary::GatewayError {
        kind: crate::boundary::ErrorKind::InvalidInput,
        detail: "invalid stored compaction report".into(),
        source: Some(error.into()),
    };
    let fields: Members<'_> = serde_json::from_slice(bytes).map_err(convert)?;
    let field = |key| {
        fields
            .get(key)
            .and_then(|raw| serde_json::from_str::<&str>(raw.get()).ok())
    };
    if field("type") != Some("compact_done") || field("role") != Some("event") {
        return Ok(None);
    }
    let mut report = crate::boundary::storage::HistoryRecord::default();
    for (key, value) in fields {
        let value = if RECEIPT_KEYS.contains(&key.as_str()) {
            restore_field(value).map_err(convert)?
        } else {
            other(value)?
        };
        report.insert(key, value);
    }
    Ok(Some(report))
}

pub(crate) fn decode_pending(bytes: &[u8]) -> serde_json::Result<Document> {
    let fields: Members<'_> = serde_json::from_slice(bytes)?;
    fields
        .into_iter()
        .map(|(key, raw)| {
            let value = if key == "usage" && raw.get().starts_with('{') {
                let usage: Members<'_> = serde_json::from_str(raw.get())?;
                Value::Object(
                    usage
                        .into_iter()
                        .map(|(key, raw)| {
                            let value = if USAGE_KEYS.contains(&key.as_str()) {
                                restore_field(raw)?
                            } else {
                                serde_json::from_str(raw.get())?
                            };
                            Ok((key, value))
                        })
                        .collect::<serde_json::Result<_>>()?,
                )
            } else {
                serde_json::from_str(raw.get())?
            };
            Ok((key, value))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn provider_integers_floats_and_bounds_are_distinct() {
        for (raw, expected) in [
            ("0", "0"),
            ("-0", "0"),
            ("-37", "-37"),
            ("9223372036854775807", "9223372036854775807"),
            ("9223372036854775808", "9223372036854775808"),
            ("18446744073709551615", "18446744073709551615"),
            ("18446744073709551616", "18446744073709551616"),
            ("-18446744073709551616", "-18446744073709551616"),
            ("9.007199254740992e15", "9007199254740992"),
            ("-9.223372036854776e18", "-9223372036854775808"),
            ("true", "1"),
            ("false", "0"),
            ("\"12.0\"", "12"),
        ] {
            let raw = RawValue::from_string(raw.into()).unwrap();
            let count = TokenCount::from_provider(&raw).unwrap();
            assert_eq!(count.0.to_string(), expected);
            assert_eq!(
                TokenCount::from_value(&count.clone().into_value()),
                Some(count)
            );
        }
        for raw in [
            "1.25",
            "9.223372036854776e18",
            "1e309",
            "null",
            "[]",
            "{}",
            "\"01\"",
        ] {
            let raw = RawValue::from_string(raw.into()).unwrap();
            assert!(TokenCount::from_provider(&raw).is_none(), "{raw}");
        }
        let long_float = RawValue::from_string(format!("1.{}", "0".repeat(MAX_DIGITS))).unwrap();
        assert_eq!(
            TokenCount::from_provider(&long_float).unwrap().as_u64(),
            Some(1)
        );
        assert!(TokenCount::integer("-").is_none());
        assert!(TokenCount::integer(&"9".repeat(MAX_DIGITS + 1)).is_none());
        let largest = TokenCount::integer(&"9".repeat(MAX_DIGITS)).unwrap();
        let sum = largest.add(&1.into(), &TokenCount::default());
        assert!(!sum.fits_python_decimal());
        let field = sum.clone().into_value();
        assert_eq!(TokenCount::from_value(&field), Some(sum));
        let document = Document::from_iter([("prompt_tokens".into(), field)]);
        assert!(serde_json::to_string(&CountFields(&document, &USAGE_KEYS)).is_err());
        let negative = TokenCount::integer("-18446744073709551616").unwrap();
        assert_eq!(negative.add(&u64::MAX.into(), &6.into()).as_u64(), Some(5));
        assert_eq!(format!("{largest:?}"), "<wide token count>");
    }

    #[test]
    fn report_and_pending_emit_exact_literals_without_touching_other_objects() {
        let wide = format!("1{}", "0".repeat(309));
        let report = format!(
            r#"{{"role":"event","type":"compact_done","original_tokens":{wide},"compressed_tokens":7}}"#
        );
        let decode = |raw: &RawValue| {
            serde_json::from_str(raw.get()).map_err(|err| {
                crate::boundary::GatewayError::new(
                    crate::boundary::ErrorKind::InvalidInput,
                    err.to_string(),
                )
            })
        };
        let fields = decode_report(report.as_bytes(), decode).unwrap().unwrap();
        assert!(valid_receipt(&fields));
        assert_eq!(
            serde_json::to_string(&Report(&fields, CompactFormatter)).unwrap(),
            report
        );
        let live = json!([fields, false]);
        assert_eq!(
            serde_json::to_string(&Reports(live.as_array().unwrap(), CompactFormatter)).unwrap(),
            format!("[{report},false]")
        );
        let pending = format!(
            r#"{{"timestamp":"now","usage":{{"prompt_tokens":{wide},"completion_tokens":7}},"irrelevant":{{"$wing::compact_token_count":"8"}}}}"#
        );
        let fields = decode_pending(pending.as_bytes()).unwrap();
        assert_eq!(serde_json::to_string(&Pending(&fields)).unwrap(), pending);
        assert_eq!(fields["irrelevant"][EXCESS], "8");
        let cold_none = decode_pending(br#"{"usage":null,"disagreed":true}"#).unwrap();
        assert_eq!(
            serde_json::to_string(&Pending(&cold_none)).unwrap(),
            r#"{"usage":null,"disagreed":true}"#
        );
        let raw = br#"{"role":"event","type":"compact_done","original_tokens":{"$wing::compact_token_count":"7"},"compressed_tokens":0}"#;
        assert!(decode_report(raw, decode).is_err());
        assert!(
            decode_report(br#"{"role":"user","content":"compact_done"}"#, decode)
                .unwrap()
                .is_none()
        );
        assert!(TokenCount::from_value(&json!({EXCESS: wide, "extra": true})).is_none());
        assert!(TokenCount::from_value(&Value::Null).is_none());
    }
}
