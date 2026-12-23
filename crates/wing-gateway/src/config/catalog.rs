use std::sync::OnceLock;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::public_url;
use crate::boundary::Document;

// Serialized from the BASE settings catalog. Metadata drives both API projection and normalization.
const CATALOG: &str = include_str!("catalog.json");

pub(super) fn root() -> &'static Node {
    #[derive(Deserialize)]
    struct Catalog {
        root: Node,
    }
    static ROOT: OnceLock<Node> = OnceLock::new();
    ROOT.get_or_init(|| {
        serde_json::from_str::<Catalog>(CATALOG)
            .expect("embedded settings catalog")
            .root
    })
}

pub(super) fn schema() -> Document {
    static SCHEMA: OnceLock<Document> = OnceLock::new();
    SCHEMA
        .get_or_init(|| serde_json::from_str(CATALOG).expect("embedded settings catalog"))
        .clone()
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Problem {
    pub path: Option<String>,
    pub kind: &'static str,
    pub message: String,
    pub hint: Option<&'static str>,
}

impl Problem {
    pub(super) fn document(message: impl Into<String>) -> Self {
        Self {
            path: None,
            kind: "invalid_value",
            message: message.into(),
            hint: Some("修复 config.yaml（或从 config.yaml.bak 恢复）后重试"),
        }
    }

    pub(super) fn field(path: &str, kind: &'static str, message: impl Into<String>) -> Self {
        Self {
            path: Some(path.to_owned()),
            kind,
            message: message.into(),
            hint: None,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Kind {
    Object,
    List,
    Map,
    Bool,
    Str,
    Secret,
    Int,
    Float,
    Enum,
}

#[derive(Deserialize)]
struct Choice {
    value: String,
}

#[derive(Deserialize)]
pub(super) struct Node {
    key: String,
    kind: Kind,
    children: Vec<Node>,
    element: Option<Box<Node>>,
    required: bool,
    nullable: bool,
    default: Value,
    min: Option<f64>,
    max: Option<f64>,
    exclusive_min: bool,
    min_length: Option<usize>,
    min_items: Option<usize>,
    choices: Vec<Choice>,
}

impl Node {
    pub(super) fn effective(
        &self,
        value: Option<&Value>,
        path: &str,
        problems: &mut Vec<Problem>,
    ) -> Value {
        let Some(value) = value else {
            if self.required {
                if matches!(path, "agents" | "providers") {
                    problems.push(Problem::field(
                        path,
                        "empty_list",
                        format!("{path} list cannot be empty"),
                    ));
                } else {
                    problems.push(Problem::field(path, "missing_required", "Field required"));
                }
            }
            return match self.kind {
                Kind::Object => self.effective(Some(&json!({})), path, problems),
                Kind::List => self.effective(Some(&json!([])), path, problems),
                _ => self.default.clone(),
            };
        };
        if value.is_null() && self.nullable {
            return Value::Null;
        }
        match self.normalize(value, path, problems) {
            Some(normalized) => normalized,
            None => {
                problems.push(Problem::field(path, "invalid_value", self.expected()));
                Value::Null
            }
        }
    }

    fn normalize(&self, value: &Value, path: &str, problems: &mut Vec<Problem>) -> Option<Value> {
        let normalized = match self.kind {
            Kind::Object => {
                let input = value.as_object()?;
                Value::Object(
                    self.children
                        .iter()
                        .map(|child| {
                            let subpath = child_path(path, &child.key);
                            let value = child.effective(input.get(&child.key), &subpath, problems);
                            (child.key.clone(), value)
                        })
                        .collect(),
                )
            }
            Kind::List => {
                let items = value.as_array()?;
                if let Some(minimum) = self.min_items
                    && items.len() < minimum
                {
                    let kind = if path.ends_with(".models") {
                        "missing_required"
                    } else {
                        "empty_list"
                    };
                    if !problems
                        .iter()
                        .any(|p| p.path.as_deref() == Some(path) && p.kind == kind)
                    {
                        let message = if kind == "missing_required" {
                            "providers[].models must declare at least one model (the model catalog comes from configuration only)".into()
                        } else {
                            format!("{path} list cannot be empty")
                        };
                        problems.push(Problem::field(path, kind, message));
                    }
                }
                let element = self.element.as_ref().expect("list element in catalog");
                Value::Array(
                    items
                        .iter()
                        .enumerate()
                        .map(|(index, item)| {
                            element.effective(Some(item), &format!("{path}[{index}]"), problems)
                        })
                        .collect(),
                )
            }
            Kind::Map => {
                let map = value.as_object()?;
                match &self.element {
                    Some(element) => Value::Object(
                        map.iter()
                            .map(|(key, value)| {
                                (
                                    key.clone(),
                                    element.effective(Some(value), &map_path(path, key), problems),
                                )
                            })
                            .collect(),
                    ),
                    None => value.clone(),
                }
            }
            Kind::Bool => boolean(value, path == "memory.index_history")?.into(),
            Kind::Int => integer(value)?.into(),
            Kind::Float => number(value, path == "memory.dream_idle_seconds")?.into(),
            Kind::Str | Kind::Secret | Kind::Enum => {
                let text = value.as_str()?;
                let free_enum = matches!(self.key.as_str(), "reasoning_effort" | "level" | "role");
                let choice = self.kind != Kind::Enum
                    || free_enum
                    || self.choices.iter().any(|choice| choice.value == text);
                if !choice
                    || self
                        .min_length
                        .is_some_and(|min| text.chars().count() < min)
                {
                    return None;
                }
                value.clone()
            }
        };
        if let Some(n) = normalized.as_f64()
            && (self
                .min
                .is_some_and(|min| n < min || (self.exclusive_min && n == min))
                || self.max.is_some_and(|max| n > max))
        {
            let range = match (self.min, self.max) {
                (Some(min), Some(max)) => format!("must be between {min} and {max}"),
                (Some(min), None) if self.exclusive_min => format!("must be greater than {min}"),
                (Some(min), None) => format!("must be at least {min}"),
                (None, Some(max)) => format!("must be at most {max}"),
                (None, None) => unreachable!("no numeric constraint"),
            };
            problems.push(Problem::field(
                path,
                "invalid_value",
                format!("{} {range}", self.key),
            ));
        }
        Some(normalized)
    }

    fn expected(&self) -> &'static str {
        match self.kind {
            Kind::Object | Kind::Map => "Expected a mapping",
            Kind::List => "Expected a list",
            Kind::Str | Kind::Secret => "Expected a string",
            Kind::Enum => "Expected a supported value",
            Kind::Int => "Expected an integer",
            Kind::Float => "Expected a finite number",
            Kind::Bool => "Expected a boolean",
        }
    }

    pub(super) fn masked(
        &self,
        value: Option<&Value>,
        path: &str,
        secrets: &mut Document,
    ) -> Option<Value> {
        if self.kind == Kind::Secret {
            let state = match value {
                None => "absent",
                Some(Value::Null) => "empty",
                Some(Value::String(s)) if s.is_empty() => "empty",
                Some(_) => "set",
            };
            let hint = value.and_then(Value::as_str).and_then(|s| {
                (s.chars().count() >= 8).then(|| {
                    s.chars()
                        .rev()
                        .take(4)
                        .collect::<Vec<_>>()
                        .into_iter()
                        .rev()
                        .collect::<String>()
                })
            });
            secrets.insert(path.into(), json!({"state": state, "hint": hint}));
            return value.map(|_| Value::Null);
        }
        let value = value?;
        Some(match self.kind {
            Kind::Object => value.as_object().map_or(Value::Null, |map| {
                Value::Object(
                    self.children
                        .iter()
                        .filter_map(|child| {
                            child
                                .masked(map.get(&child.key), &child_path(path, &child.key), secrets)
                                .map(|v| (child.key.clone(), v))
                        })
                        .collect(),
                )
            }),
            Kind::Map => value
                .as_object()
                .map_or(Value::Null, |map| match &self.element {
                    Some(element) => Value::Object(
                        map.iter()
                            .filter_map(|(key, val)| {
                                element
                                    .masked(Some(val), &map_path(path, key), secrets)
                                    .map(|v| (key.clone(), v))
                            })
                            .collect(),
                    ),
                    None => redact_map(value),
                }),
            Kind::List => value.as_array().map_or(Value::Null, |items| {
                let element = self.element.as_ref().expect("list element in catalog");
                Value::Array(
                    items
                        .iter()
                        .enumerate()
                        .map(|(index, item)| {
                            element
                                .masked(Some(item), &format!("{path}[{index}]"), secrets)
                                .unwrap_or(Value::Null)
                        })
                        .collect(),
                )
            }),
            _ if self.key == "base_url" => value
                .as_str()
                .map_or(Value::Null, |url| public_url(url).into()),
            _ if value.is_object() || value.is_array() => Value::Null,
            _ => value.clone(),
        })
    }
}

fn child_path(path: &str, key: &str) -> String {
    if path.is_empty() {
        key.to_owned()
    } else {
        format!("{path}.{key}")
    }
}

fn map_path(path: &str, key: &str) -> String {
    let mut bytes = key.bytes();
    if bytes
        .next()
        .is_some_and(|b| b.is_ascii_alphabetic() || b == b'_')
        && bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_')
    {
        child_path(path, key)
    } else {
        format!("{path}[{}]", json!(key))
    }
}

fn number(value: &Value, strict: bool) -> Option<f64> {
    value
        .as_f64()
        .or_else(|| {
            if strict {
                return None;
            }
            value
                .as_str()
                .and_then(|s| s.trim().parse().ok())
                .or_else(|| value.as_bool().map(|b| f64::from(u8::from(b))))
        })
        .filter(|f| f.is_finite())
}

fn integer(value: &Value) -> Option<i64> {
    value
        .as_i64()
        .or_else(|| value.as_str().and_then(|s| s.trim().parse().ok()))
        .or_else(|| {
            let f = number(value, false)?;
            (f.fract() == 0.0 && f >= i64::MIN as f64 && f < -(i64::MIN as f64)).then_some(f as i64)
        })
}

fn boolean(value: &Value, strict: bool) -> Option<bool> {
    value.as_bool().or_else(|| {
        if strict {
            return None;
        }
        match value.as_str().map(str::to_ascii_lowercase).as_deref() {
            Some("true" | "t" | "yes" | "y" | "on" | "1") => Some(true),
            Some("false" | "f" | "no" | "n" | "off" | "0") => Some(false),
            _ => match value.as_f64() {
                Some(0.0) => Some(false),
                Some(1.0) => Some(true),
                _ => None,
            },
        }
    })
}

fn redact_map(value: &Value) -> Value {
    match value {
        Value::Array(items) => Value::Array(items.iter().map(redact_map).collect()),
        Value::Object(map) => Value::Object(
            map.iter()
                .map(|(key, value)| {
                    let secret = matches!(
                        key.to_ascii_lowercase().replace('-', "_").as_str(),
                        "key"
                            | "api_key"
                            | "x_api_key"
                            | "authorization"
                            | "password"
                            | "token"
                            | "access_token"
                            | "secret"
                    );
                    (
                        key.clone(),
                        if secret {
                            Value::Null
                        } else {
                            redact_map(value)
                        },
                    )
                })
                .collect(),
        ),
        _ => value.clone(),
    }
}
