use std::{
    collections::{BTreeMap, BTreeSet},
    fmt,
};

use serde::{
    Deserialize, Deserializer,
    de::{MapAccess, Visitor},
};
use serde_json::{Value, value::RawValue};

use super::super::wire::{HttpError, HttpResult};

const INVALID_OBJECT: &str = "Input should be a valid dictionary or object to extract fields from";
const MAX_ISSUES: usize = 64;

pub(in crate::session::http) trait Input: Sized {
    fn read(field: Field<'_>, issues: &mut Issues) -> Option<Self>;
}

pub(in crate::session::http) fn decode<T: Input>(body: &[u8]) -> HttpResult<T> {
    let raw: &RawValue =
        serde_json::from_slice(body).map_err(|_| HttpError::validation("JSON decode error"))?;
    let mut issues = Issues::default();
    let field = Field {
        raw: (raw.get() != "null").then_some(raw),
        path: String::new(),
    };
    T::read(field, &mut issues).ok_or_else(|| issues.into_error())
}

#[derive(Default)]
pub(in crate::session::http) struct Issues {
    validation: Vec<&'static str>,
    unencodable: Vec<(String, String)>,
    truncated: bool,
}

impl Issues {
    pub(super) fn invalid<T>(&mut self, detail: &'static str) -> Option<T> {
        if self.validation.len() < MAX_ISSUES {
            self.validation.push(detail);
        } else {
            self.truncated = true;
        }
        None
    }

    fn non_utf8(&mut self, path: String, raw: &str) -> Option<String> {
        if self.unencodable.len() < MAX_ISSUES {
            self.unencodable
                .push((path, raw[1..raw.len() - 1].to_owned()));
        }
        None
    }

    fn into_error(self) -> HttpError {
        if !self.validation.is_empty() {
            let mut detail = self.validation.join("; ");
            if self.truncated {
                detail.push_str("; additional validation errors omitted");
            }
            return HttpError::validation(detail);
        }
        let Some((path, raw)) = self.unencodable.first() else {
            return HttpError::validation(INVALID_OBJECT);
        };
        let suffix = "must be UTF-8 encodable (lone surrogates are not valid UTF-8)";
        if path.starts_with("agent.") {
            let names: Vec<_> = self
                .unencodable
                .iter()
                .filter_map(|(path, _)| path.strip_prefix("agent."))
                .collect();
            return HttpError::bad(format!(
                "agent override must be UTF-8 encodable: {} (lone surrogates are not valid UTF-8)",
                names.join(", ")
            ));
        }
        if ["tags[", "add[", "remove["]
            .iter()
            .any(|prefix| path.starts_with(prefix))
        {
            return HttpError::bad(format!("invalid tag '{raw}': {suffix}"));
        }
        HttpError::bad(format!("{path} {suffix}"))
    }
}

pub(in crate::session::http) struct Field<'a> {
    pub(super) raw: Option<&'a RawValue>,
    path: String,
}

impl<'a> Field<'a> {
    pub(super) fn required(&self, issues: &mut Issues) -> Option<&'a RawValue> {
        self.raw.or_else(|| issues.invalid("Field required"))
    }

    pub(super) fn object(self, issues: &mut Issues) -> Option<Object<'a>> {
        let raw = self.required(issues)?;
        let Ok(RawMembers(members)) = serde_json::from_str(raw.get()) else {
            return issues.invalid(INVALID_OBJECT);
        };
        Some(Object {
            members,
            path: self.path,
        })
    }
}

struct ObjectKey(Option<String>);

impl<'de> Deserialize<'de> for ObjectKey {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct KeyVisitor;
        impl Visitor<'_> for KeyVisitor {
            type Value = ObjectKey;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a JSON member name")
            }

            fn visit_bytes<E: serde::de::Error>(self, bytes: &[u8]) -> Result<ObjectKey, E> {
                Ok(ObjectKey(
                    std::str::from_utf8(bytes).ok().map(str::to_owned),
                ))
            }
        }
        deserializer.deserialize_bytes(KeyVisitor)
    }
}

struct RawMembers<'a>(BTreeMap<String, &'a RawValue>);

impl<'de> Deserialize<'de> for RawMembers<'de> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct MembersVisitor;
        impl<'de> Visitor<'de> for MembersVisitor {
            type Value = RawMembers<'de>;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a JSON object")
            }

            fn visit_map<A: MapAccess<'de>>(
                self,
                mut access: A,
            ) -> Result<RawMembers<'de>, A::Error> {
                let mut members = BTreeMap::new();
                while let Some((ObjectKey(key), value)) =
                    access.next_entry::<ObjectKey, &RawValue>()?
                {
                    // Invalid UTF-8 cannot name a known protocol field.
                    if let Some(key) = key {
                        members.insert(key, value);
                    }
                }
                Ok(RawMembers(members))
            }
        }
        deserializer.deserialize_map(MembersVisitor)
    }
}

pub(super) struct Object<'a> {
    members: BTreeMap<String, &'a RawValue>,
    path: String,
}

impl<'a> Object<'a> {
    pub(super) fn field(&self, key: &str) -> Field<'a> {
        let path = if self.path.is_empty() {
            key.to_owned()
        } else {
            format!("{}.{key}", self.path)
        };
        Field {
            raw: self.members.get(key).copied(),
            path,
        }
    }
}

impl Input for String {
    fn read(field: Field<'_>, issues: &mut Issues) -> Option<Self> {
        let raw = field.required(issues)?.get();
        if !raw.starts_with('"') {
            return issues.invalid("Input should be a valid string");
        }
        serde_json::from_str(raw)
            .ok()
            .or_else(|| issues.non_utf8(field.path, raw))
    }
}

impl<T: Input> Input for Option<T> {
    fn read(field: Field<'_>, issues: &mut Issues) -> Option<Self> {
        if field.raw.is_none_or(|raw| raw.get() == "null") {
            return Some(None);
        }
        T::read(field, issues).map(Some)
    }
}

impl<T: Input> Input for Vec<T> {
    fn read(field: Field<'_>, issues: &mut Issues) -> Option<Self> {
        let raw = field.required(issues)?;
        let Ok(items) = serde_json::from_str::<Vec<&RawValue>>(raw.get()) else {
            return issues.invalid("Input should be a valid list");
        };
        let len = items.len();
        let values: Vec<_> = items
            .into_iter()
            .enumerate()
            .filter_map(|(index, raw)| {
                T::read(
                    Field {
                        raw: Some(raw),
                        path: format!("{}[{index}]", field.path),
                    },
                    issues,
                )
            })
            .collect();
        (values.len() == len).then_some(values)
    }
}

impl Input for BTreeSet<String> {
    fn read(field: Field<'_>, issues: &mut Issues) -> Option<Self> {
        Some(Vec::<String>::read(field, issues)?.into_iter().collect())
    }
}

impl Input for bool {
    fn read(field: Field<'_>, issues: &mut Issues) -> Option<Self> {
        let raw = field.required(issues)?;
        let failure = "Input should be a valid boolean";
        match serde_json::from_str::<Value>(raw.get()) {
            Ok(Value::Bool(value)) => Some(value),
            Ok(Value::Number(value)) => match value.as_f64() {
                Some(0.0) => Some(false),
                Some(1.0) => Some(true),
                Some(value) if value.fract() == 0.0 => {
                    issues.invalid("Input should be a valid boolean, unable to interpret input")
                }
                _ => issues.invalid(failure),
            },
            Ok(Value::String(value)) => match value.to_ascii_lowercase().as_str() {
                "0" | "off" | "f" | "false" | "n" | "no" => Some(false),
                "1" | "on" | "t" | "true" | "y" | "yes" => Some(true),
                _ => issues.invalid("Input should be a valid boolean, unable to interpret input"),
            },
            _ => issues.invalid(failure),
        }
    }
}

impl Input for i64 {
    fn read(field: Field<'_>, issues: &mut Issues) -> Option<Self> {
        let raw = field.required(issues)?;
        match serde_json::from_str::<Value>(raw.get()) {
            Ok(Value::Bool(value)) => Some(i64::from(value)),
            Ok(Value::String(value)) => parse_int_text(&value).or_else(|| {
                issues.invalid(
                    "Input should be a valid integer, unable to parse string as an integer",
                )
            }),
            Ok(Value::Number(value)) => parse_int_text(&value.to_string()).or_else(|| {
                issues
                    .invalid("Input should be a valid integer, got a number with a fractional part")
            }),
            _ => issues.invalid("Input should be a valid integer"),
        }
    }
}

pub(super) fn parse_int_text(value: &str) -> Option<i64> {
    let value = value.trim();
    let value = match value.split_once('.') {
        Some((integral, fraction))
            if !fraction.is_empty() && fraction.bytes().all(|b| b == b'0') =>
        {
            integral
        }
        _ => value,
    };
    value.parse().ok()
}
