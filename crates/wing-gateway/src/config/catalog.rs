use std::sync::OnceLock;

use serde::{Deserialize, Serialize};
use serde_json::{Number, Value, json};

use super::{
    input::{YamlKey, YamlMap, YamlValue},
    provider_values::{encode_wide, is_wide_field, oversized_literal, wide_literal},
    public_url,
};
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
    #[serde(skip)]
    pub(super) public_message: Option<String>,
}

impl Problem {
    pub(super) fn document(message: impl Into<String>) -> Self {
        Self {
            path: None,
            public_message: None,
            kind: "invalid_value",
            message: message.into(),
            hint: Some("修复 config.yaml（或从 config.yaml.bak 恢复）后重试"),
        }
    }

    pub(super) fn field(path: &str, kind: &'static str, message: impl Into<String>) -> Self {
        Self {
            path: Some(path.to_owned()),
            public_message: None,
            kind,
            message: message.into(),
            hint: match kind {
                "unknown_reference" => Some("把 agents[].model 改成上面列出的某个 id"),
                _ => None,
            },
        }
    }
}

#[derive(Default)]
pub(super) struct Problems {
    items: Vec<Problem>,
    seen: std::collections::HashSet<(Option<String>, &'static str)>,
    model_catalog_empty: bool,
}

impl Problems {
    pub(super) fn push(&mut self, problem: Problem) {
        if problem.kind == "unknown_reference" && self.model_catalog_empty {
            return;
        }
        if self.seen.insert((problem.path.clone(), problem.kind)) {
            self.items.push(problem);
        }
    }

    pub(super) fn into_items(self) -> Vec<Problem> {
        self.items
    }
}

pub(super) fn project_yaml(
    value: YamlValue,
    schema: Option<&Node>,
    path: &str,
    problems: &mut Problems,
) -> Value {
    match value.into_node() {
        YamlValue::RawScalar(text) if schema.is_some_and(|node| node.key == "max_retry_delay") => {
            if let Some(value) = super::provider_values::encode_delay(&text) {
                value
            } else if let Some(decimal) = super::extension::decimal(&text) {
                encode_wide(decimal)
            } else {
                problems.push(Problem::field(path, "invalid_value", "Expected a number"));
                Value::Null
            }
        }
        YamlValue::RawScalar(text)
            if schema.is_some_and(|node| node.kind == Kind::Int && is_wide_field(&node.key))
                && let Some(value) = super::extension::decimal(&text).and_then(|decimal| {
                    oversized_literal(&schema.expect("integer field").key, &decimal)
                }) =>
        {
            encode_wide(value)
        }
        YamlValue::Tagged(..)
        | YamlValue::RawScalar(_)
        | YamlValue::Merge
        | YamlValue::RecursiveAlias(_) => {
            problems.push(Problem::field(
                path,
                "invalid_value",
                "YAML value cannot be represented as a configuration JSON value",
            ));
            if schema.is_some_and(|node| node.kind == Kind::Secret) {
                Value::Object(Document::new())
            } else {
                Value::Null
            }
        }
        YamlValue::Scalar(value) => value,
        YamlValue::List(_) if schema.is_some_and(|node| node.kind != Kind::List) => {
            Value::Array(Vec::new())
        }
        YamlValue::List(items) => {
            let element = schema.and_then(|schema| schema.element.as_deref());
            Value::Array(
                items
                    .into_iter()
                    .enumerate()
                    .map(|(i, value)| {
                        project_yaml(
                            value,
                            element,
                            &if schema.is_some() {
                                format!("{path}[{i}]")
                            } else {
                                path.to_owned()
                            },
                            problems,
                        )
                    })
                    .collect(),
            )
        }
        YamlValue::Mapping(_)
            if schema.is_some_and(|node| !matches!(node.kind, Kind::Object | Kind::Map)) =>
        {
            Value::Object(Document::new())
        }
        YamlValue::Mapping(map)
            if schema.is_some_and(|node| node.kind == Kind::Map && node.element.is_none()) =>
        {
            let projected = extension_map(&map);
            if projected.len() != map.len() {
                problems.push(Problem::field(
                    path,
                    "invalid_value",
                    "Freeform values must have a lossless JSON representation",
                ));
            }
            Value::Object(projected)
        }
        YamlValue::Shared(_) => unreachable!("unwrapped YAML node"),
        YamlValue::Mapping(map) => Value::Object(
            map.into_iter()
                .filter_map(|(key, value)| {
                    let YamlKey::Text(key) = key else {
                        if schema.is_none_or(|node| node.kind == Kind::Map) {
                            problems.push(Problem::field(
                                path,
                                "invalid_value",
                                "Expected string mapping keys",
                            ));
                        }
                        return None;
                    };
                    let (node, child) = match schema {
                        Some(schema) if schema.kind == Kind::Object => {
                            let child = schema.children.iter().find(|child| child.key == key)?;
                            (Some(child), child_path(path, &key))
                        }
                        Some(schema) if schema.kind == Kind::Map && schema.element.is_some() => {
                            (schema.element.as_deref(), map_path(path, &key))
                        }
                        _ => (None, path.to_owned()),
                    };
                    Some((key, project_yaml(value, node, &child, problems)))
                })
                .collect(),
        ),
    }
}

pub(super) fn extension_map(map: &YamlMap) -> Document {
    project_extensions(map, true)
}

fn project_extensions(map: &YamlMap, thinking: bool) -> Document {
    let mut projected = Document::new();
    let mut used = std::collections::HashSet::new();
    let mut collisions = std::collections::HashSet::new();
    for (key, value) in map {
        let Some(key) = extension_key(key) else {
            continue;
        };
        if !used.insert(key.clone()) {
            collisions.insert(key);
            continue;
        }
        let value = if thinking
            && key == "thinking"
            && let YamlValue::Mapping(map) = value.get()
        {
            let fields = project_extensions(map, false);
            (fields.len() == map.len()).then_some(Value::Object(fields))
        } else {
            super::extension::project(value)
        };
        if let Some(value) = value {
            projected.insert(key, value);
        }
    }
    projected.retain(|key, _| !collisions.contains(key));
    projected
}

pub(super) fn extension_key(key: &YamlKey) -> Option<String> {
    match key {
        YamlKey::Text(key) => Some(key.clone()),
        YamlKey::Scalar { yaml, .. } => super::extension::decimal(yaml).or_else(|| {
            serde_json::from_str::<Value>(yaml)
                .ok()
                .map(|scalar| scalar.to_string())
        }),
        YamlKey::Unsupported => None,
    }
}

#[derive(Clone, Copy, PartialEq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(super) enum Kind {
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
    pub(super) key: String,
    pub(super) kind: Kind,
    pub(super) children: Vec<Node>,
    pub(super) element: Option<Box<Node>>,
    pub(super) required: bool,
    pub(super) section: Option<String>,
    pub(super) has_default: bool,
    pub(super) apply: String,
    nullable: bool,
    pub(super) default: Value,
    min: Option<f64>,
    max: Option<f64>,
    exclusive_min: bool,
    min_length: Option<usize>,
    min_items: Option<usize>,
    choices: Vec<Choice>,
}

impl Node {
    pub(super) fn identity_field(&self) -> Option<&'static str> {
        // BASE Config.providers declares identity_field="name". This is internal catalog metadata.
        (self.key == "providers").then_some("name")
    }

    pub(super) fn effective(
        &self,
        value: Option<&Value>,
        path: &str,
        problems: &mut Problems,
    ) -> Value {
        let Some(value) = value else {
            if self.required {
                problems.push(Problem::field(path, "missing_required", "Field required"));
                if matches!(path, "agents" | "providers") {
                    problems.push(empty_list(path));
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
            Some(normalized) => {
                if path.is_empty() {
                    problems.model_catalog_empty = normalized["providers"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .flat_map(|p| p["models"].as_array().into_iter().flatten())
                        .all(|model| {
                            model["name"]
                                .as_str()
                                .is_none_or(|name| name.is_empty() || name != name.trim())
                        });
                }
                normalized
            }
            None => {
                let mut problem = Problem::field(path, "invalid_value", self.expected());
                if self.kind == Kind::Object
                    && value.is_string()
                    && path.starts_with("providers[")
                    && path.contains("].models[")
                    && path.bytes().filter(|&c| c == b'.').count() == 1
                {
                    problem.hint = Some(
                        "模型声明只接受对象形态：把 `- dfmodel` 写成 `- name: dfmodel`（id 缺省 = 调用名）",
                    );
                }
                problems.push(problem);
                Value::Null
            }
        }
    }

    fn normalize(&self, value: &Value, path: &str, problems: &mut Problems) -> Option<Value> {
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
                    let message = if kind == "missing_required" {
                        "providers[].models must declare at least one model (the model catalog comes from configuration only)".into()
                    } else {
                        format!("{path} list cannot be empty")
                    };
                    if kind == "empty_list" {
                        problems.push(empty_list(path));
                    } else {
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
            Kind::Int if is_wide_field(&self.key) => {
                if wide_literal(value).is_some() {
                    value.clone()
                } else if let Some(wide) = value
                    .as_str()
                    .and_then(|text| oversized_literal(&self.key, text))
                {
                    encode_wide(wide)
                } else {
                    Value::Number(wide_provider_integer(value)?)
                }
            }
            Kind::Int => integer(value)?.into(),
            Kind::Float if self.key == "max_retry_delay" => {
                let delay = super::provider_values::retry_delay(value)
                    .or_else(|| super::provider_values::parse_delay(value.as_str()?))
                    .or_else(|| number(value, false))?;
                if delay.is_finite() {
                    delay.into()
                } else {
                    super::provider_values::encode_delay(super::provider_values::delay_literal(
                        delay,
                    ))?
                }
            }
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

    fn expected(&self) -> String {
        if self.kind == Kind::Enum {
            let allowed = self
                .choices
                .iter()
                .map(|choice| format!("'{}'", choice.value))
                .collect::<Vec<_>>();
            return match allowed.split_last() {
                Some((last, [])) => format!("Input should be {last}"),
                Some((last, rest)) => format!("Input should be {} or {last}", rest.join(", ")),
                None => "Expected a supported value".into(),
            };
        }
        match self.kind {
            Kind::Object | Kind::Map => "Expected a mapping",
            Kind::List => "Expected a list",
            Kind::Str | Kind::Secret => "Expected a string",
            Kind::Enum => "Expected a supported value",
            Kind::Int => "Expected an integer",
            Kind::Float => "Expected a finite number",
            Kind::Bool => "Expected a boolean",
        }
        .into()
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
            Kind::Object | Kind::Map | Kind::List if value.is_number() || value.is_boolean() => {
                value.clone()
            }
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
                    None => mask_extensions(map, path, secrets),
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
            Kind::Int if wide_literal(value).is_some() => value.clone(),
            Kind::Float if self.key == "max_retry_delay" && wide_literal(value).is_some() => {
                value.clone()
            }
            _ if value.is_object() || value.is_array() => Value::Null,
            _ => value.clone(),
        })
    }
}

pub(super) fn child_path(path: &str, key: &str) -> String {
    if path.is_empty() {
        key.to_owned()
    } else {
        format!("{path}.{key}")
    }
}

pub(super) fn map_path(path: &str, key: &str) -> String {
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

pub(super) fn integer(value: &Value) -> Option<i64> {
    value
        .as_i64()
        .or_else(|| value.as_str().and_then(|s| s.trim().parse().ok()))
        .or_else(|| {
            let f = number(value, false)?;
            (f.fract() == 0.0 && f >= i64::MIN as f64 && f < -(i64::MIN as f64)).then_some(f as i64)
        })
}

fn wide_provider_integer(value: &Value) -> Option<Number> {
    if let Some(text) = value.as_str() {
        let text = text.trim();
        let (whole, fraction) = text.split_once('.').unwrap_or((text, "0"));
        let digits = whole.strip_prefix(['+', '-']).unwrap_or(whole);
        if fraction.is_empty()
            || !fraction.bytes().all(|byte| byte == b'0')
            || !digits
                .split('_')
                .all(|group| !group.is_empty() && group.bytes().all(|byte| byte.is_ascii_digit()))
        {
            return None;
        }
        let decimal = whole.replace('_', "");
        return decimal
            .parse::<i64>()
            .map(Number::from)
            .or_else(|_| decimal.parse::<u64>().map(Number::from))
            .ok();
    }
    // Integer literals keep their unsigned representation. Float coercion keeps Pydantic's signed range.
    value
        .as_u64()
        .map(Number::from)
        .or_else(|| value.as_i64().map(Number::from))
        .or_else(|| {
            let float = number(value, false)?;
            (float.fract() == 0.0 && float.abs() < -(i64::MIN as f64))
                .then(|| Number::from(float as i64))
        })
}

pub(super) fn boolean(value: &Value, strict: bool) -> Option<bool> {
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

pub(super) fn mask_extensions(map: &Document, path: &str, secrets: &mut Document) -> Value {
    let mut visible = Document::new();
    let mut hidden = false;
    for (key, value) in map {
        let safe = match key.as_str() {
            "enable_thinking" | "preserve_thinking" if value.is_boolean() => Some(value.clone()),
            "stop"
                if value.is_string()
                    || value
                        .as_array()
                        .is_some_and(|items| items.iter().all(Value::is_string)) =>
            {
                Some(value.clone())
            }
            "temperature" | "top_p" | "top_k" | "max_tokens" | "seed" if value.is_number() => {
                Some(value.clone())
            }
            "thinking" if value.is_object() => {
                let mut thinking = Document::new();
                for (key, value) in value.as_object().expect("checked object") {
                    match key.as_str() {
                        "type"
                            if matches!(
                                value.as_str(),
                                Some("enabled" | "disabled" | "adaptive")
                            ) =>
                        {
                            thinking.insert(key.clone(), value.clone());
                        }
                        "budget_tokens" if value.is_u64() => {
                            thinking.insert(key.clone(), value.clone());
                        }
                        _ => hidden = true,
                    }
                }
                Some(Value::Object(thinking))
            }
            _ => {
                hidden = true;
                None
            }
        };
        if let Some(value) = safe {
            visible.insert(key.clone(), value);
        }
    }
    if hidden {
        secrets.insert(path.to_owned(), json!({"state":"set", "hint":null}));
    }
    Value::Object(visible)
}

fn empty_list(path: &str) -> Problem {
    let mut problem = Problem::field(path, "empty_list", format!("{path} list cannot be empty"));
    problem.hint = match path {
        "agents" => Some("至少声明一个 agent，并让它引用某个 model id"),
        "providers" => Some("至少声明一个 provider（模型目录的唯一来源）"),
        _ => None,
    };
    problem
}
