use std::collections::{BTreeMap, BTreeSet};

use axum::http::Uri;
use serde::{Deserialize, Deserializer, de::DeserializeOwned};
use serde_json::{Value, value::RawValue};
use uuid::Uuid;

use super::wire::{HttpError, HttpResult};
use crate::{
    boundary::{
        config::AgentOverrides, message::RequestContext, session::SessionStatus, storage::MediaRef,
    },
    session::api::{CreateSession, SessionListFilter, SessionUpdate},
};

const MAX_GENERATION: u64 = (1 << 53) - 1;
const MAX_MEDIA_NAME: usize = 255;

pub(super) fn decode<T: DeserializeOwned>(bytes: &[u8]) -> HttpResult<T> {
    let raw: &RawValue =
        serde_json::from_slice(bytes).map_err(|_| HttpError::validation("JSON decode error"))?;
    if raw.get() == "null" {
        return Err(HttpError::validation("Field required"));
    }
    if !raw.get().starts_with('{') {
        return Err(HttpError::validation(
            "Input should be a valid dictionary or object to extract fields from",
        ));
    }
    serde_json::from_str(raw.get()).map_err(|error| {
        let message = error.to_string();
        let detail = message.rsplit_once(" at line ").map_or(message.as_str(), |(detail, _)| detail);
        if detail.contains("surrogate") || detail == "unexpected end of hex escape" || detail == "invalid unicode code point" {
            let mut fields = Vec::new();
            collect_unencodable(raw, "", 0, &mut fields);
            if fields.iter().any(|(field, _)| field.starts_with("agent.")) {
                let offending = fields.iter().filter_map(|(field, _)| field.strip_prefix("agent.")).collect::<Vec<_>>();
                return HttpError::bad(format!(
                    "agent override must be UTF-8 encodable: {} (lone surrogates are not valid UTF-8)",
                    offending.join(", ")
                ));
            }
            if let Some((field, value)) = fields.first() {
                if field.starts_with("add[") || field.starts_with("remove[") || field.starts_with("tags[") {
                    let value = &value[1..value.len() - 1];
                    return HttpError::bad(format!("invalid tag '{value}': must be UTF-8 encodable (lone surrogates are not valid UTF-8)"));
                }
                return HttpError::bad(format!("{field} must be UTF-8 encodable (lone surrogates are not valid UTF-8)"));
            }
        }
        match detail {
            detail if detail.starts_with("missing field ") => HttpError::validation("Field required"),
            detail if detail.ends_with("expected a string") => HttpError::validation("Input should be a valid string"),
            detail if detail.ends_with("expected a sequence") => HttpError::validation("Input should be a valid list"),
            detail if detail.ends_with("expected u64") => HttpError::validation("Input should be a valid integer"),
            detail if detail.starts_with("Input should ") => HttpError::validation(detail),
            _ => HttpError::validation("Input should be a valid request object"),
        }
    })
}

fn collect_unencodable<'a>(
    raw: &'a RawValue,
    path: &str,
    depth: usize,
    fields: &mut Vec<(String, &'a str)>,
) {
    if depth > 4 || fields.len() >= 16 {
        return;
    }
    match raw.get().as_bytes().first() {
        Some(b'{') => {
            if let Ok(children) = serde_json::from_str::<BTreeMap<String, &RawValue>>(raw.get()) {
                for (key, child) in children {
                    let child_path = if path.is_empty() {
                        key
                    } else {
                        format!("{path}.{key}")
                    };
                    collect_unencodable(child, &child_path, depth + 1, fields);
                }
            }
        }
        Some(b'[') => {
            if let Ok(children) = serde_json::from_str::<Vec<&RawValue>>(raw.get()) {
                for (index, child) in children.into_iter().enumerate() {
                    collect_unencodable(child, &format!("{path}[{index}]"), depth + 1, fields);
                }
            }
        }
        Some(b'"') if serde_json::from_str::<String>(raw.get()).is_err() => {
            fields.push((path.to_owned(), raw.get()))
        }
        _ => {}
    }
}

fn default_true() -> bool {
    true
}

fn parse_bool(value: Value) -> Option<bool> {
    match value {
        Value::Bool(value) => Some(value),
        Value::Number(value) => match value.as_f64() {
            Some(0.0) => Some(false),
            Some(1.0) => Some(true),
            _ => None,
        },
        Value::String(value) => match value.to_ascii_lowercase().as_str() {
            "0" | "off" | "f" | "false" | "n" | "no" => Some(false),
            "1" | "on" | "t" | "true" | "y" | "yes" => Some(true),
            _ => None,
        },
        _ => None,
    }
}

fn required_bool<'de, D: Deserializer<'de>>(deserializer: D) -> Result<bool, D::Error> {
    parse_bool(Value::deserialize(deserializer)?)
        .ok_or_else(|| serde::de::Error::custom("Input should be a valid boolean"))
}

fn optional_bool<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<bool>, D::Error> {
    Option::<Value>::deserialize(deserializer)?
        .map(|value| {
            parse_bool(value)
                .ok_or_else(|| serde::de::Error::custom("Input should be a valid boolean"))
        })
        .transpose()
}

fn parse_int_text(value: &str) -> Option<i64> {
    let value = value.trim();
    let value = match value.split_once('.') {
        Some((integral, fraction))
            if !fraction.is_empty() && fraction.bytes().all(|digit| digit == b'0') =>
        {
            integral
        }
        _ => value,
    };
    value.parse().ok()
}

fn parse_int(value: Value) -> Option<i64> {
    match value {
        Value::Number(value) => parse_int_text(&value.to_string()),
        Value::String(value) => parse_int_text(&value),
        Value::Bool(value) => Some(i64::from(value)),
        _ => None,
    }
}

fn required_int<'de, D: Deserializer<'de>>(deserializer: D) -> Result<i64, D::Error> {
    parse_int(Value::deserialize(deserializer)?)
        .ok_or_else(|| serde::de::Error::custom("Input should be a valid integer"))
}

fn optional_int<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<i64>, D::Error> {
    Option::<Value>::deserialize(deserializer)?
        .map(|value| {
            parse_int(value)
                .ok_or_else(|| serde::de::Error::custom("Input should be a valid integer"))
        })
        .transpose()
}

#[derive(Deserialize)]
#[serde(from = "CreateFields")]
pub(super) struct Create(pub(super) CreateSession);

#[derive(Deserialize)]
struct CreateFields {
    template_name: Option<String>,
    workspace: Option<String>,
    agent: Option<Agent>,
    #[serde(default, deserialize_with = "optional_bool")]
    thinking: Option<bool>,
    backend: Option<String>,
    tags: Option<Vec<String>>,
    title: Option<String>,
    session_id: Option<String>,
    parent_session_id: Option<String>,
}

impl From<CreateFields> for Create {
    fn from(dto: CreateFields) -> Self {
        Self(CreateSession {
            template_name: dto.template_name,
            workspace: dto.workspace,
            agent: dto.agent.map(Into::into),
            thinking: dto.thinking,
            backend: dto.backend,
            tags: dto.tags.unwrap_or_default(),
            title: dto.title,
            session_id: dto.session_id,
            parent_session_id: dto.parent_session_id,
        })
    }
}

#[derive(Deserialize)]
pub(super) struct Agent {
    model_id: Option<String>,
    system_prompt: Option<String>,
    append_system_prompt: Option<String>,
    tools: Option<Vec<String>>,
    #[serde(default, deserialize_with = "optional_int")]
    max_turns: Option<i64>,
    effort: Option<String>,
    #[serde(default, deserialize_with = "optional_bool")]
    yolo: Option<bool>,
}

impl From<Agent> for AgentOverrides {
    fn from(dto: Agent) -> Self {
        Self {
            model_id: dto.model_id,
            system_prompt: dto.system_prompt,
            append_system_prompt: dto.append_system_prompt,
            tools: dto.tools,
            max_turns: dto.max_turns,
            effort: dto.effort,
            yolo: dto.yolo,
        }
    }
}

#[derive(Deserialize)]
pub(super) struct Resume {
    pub(super) session_id: String,
    pub(super) agent: Option<Agent>,
}

#[derive(Deserialize)]
pub(super) struct Fork {
    pub(super) source_session_id: String,
    pub(super) target_uuid: String,
}

#[derive(Deserialize)]
pub(super) struct Subscribe {
    pub(super) session_id: String,
    #[serde(default = "default_true", deserialize_with = "required_bool")]
    pub(super) replay: bool,
    pub(super) kinds: Option<BTreeSet<String>>,
}

#[derive(Deserialize)]
pub(super) struct Sid {
    pub(super) session_id: String,
}

#[derive(Deserialize)]
pub(super) struct Send {
    pub(super) session_id: String,
    pub(super) content: String,
    pub(super) request_id: Option<String>,
    pub(super) tool_call_id: Option<String>,
    pub(super) origin_session_id: Option<String>,
    pub(super) media: Option<Vec<Media>>,
}

#[derive(Deserialize)]
pub(super) struct Media {
    id: String,
    mime: String,
    #[serde(deserialize_with = "required_int")]
    bytes: i64,
    #[serde(deserialize_with = "required_int")]
    width: i64,
    #[serde(deserialize_with = "required_int")]
    height: i64,
    name: Option<String>,
}

impl TryFrom<Media> for MediaRef {
    type Error = HttpError;

    fn try_from(dto: Media) -> HttpResult<Self> {
        if dto
            .name
            .as_ref()
            .is_some_and(|name| name.chars().count() > MAX_MEDIA_NAME)
        {
            return Err(HttpError::validation(
                "String should have at most 255 characters",
            ));
        }
        Ok(Self {
            id: dto.id,
            mime: dto.mime,
            bytes: dto.bytes,
            width: dto.width,
            height: dto.height,
            name: dto.name,
        })
    }
}

#[derive(Deserialize)]
pub(super) struct Update {
    pub(super) session_id: String,
    pub(super) model_id: Option<String>,
    pub(super) agent: Option<String>,
    pub(super) title: Option<String>,
    #[serde(default, deserialize_with = "optional_bool")]
    pub(super) thinking: Option<bool>,
    pub(super) reasoning_effort: Option<String>,
    #[serde(default, deserialize_with = "optional_bool")]
    pub(super) yolo: Option<bool>,
    pub(super) workspace: Option<String>,
    pub(super) tools: Option<Vec<String>>,
}

impl Update {
    pub(super) fn split(self) -> HttpResult<(String, SessionUpdate)> {
        let Self {
            session_id,
            model_id,
            agent,
            title,
            thinking,
            reasoning_effort,
            yolo,
            workspace,
            tools,
        } = self;
        if model_id.is_none()
            && agent.is_none()
            && title.is_none()
            && thinking.is_none()
            && reasoning_effort.is_none()
            && yolo.is_none()
            && workspace.is_none()
            && tools.is_none()
        {
            return Err(HttpError::bad("at least one update field is required"));
        }
        Ok((
            session_id,
            SessionUpdate {
                model_id,
                agent,
                title,
                thinking,
                reasoning_effort,
                yolo,
                workspace,
                tools,
            },
        ))
    }
}

#[derive(Deserialize)]
pub(super) struct Tag {
    pub(super) session_id: String,
    pub(super) add: Option<Vec<String>>,
    pub(super) remove: Option<Vec<String>>,
}

#[derive(Deserialize)]
pub(super) struct Rewind {
    pub(super) session_id: String,
    pub(super) target_uuid: String,
}

#[derive(Deserialize)]
pub(super) struct Archive {
    pub(super) session_id: String,
    #[serde(default = "default_true", deserialize_with = "required_bool")]
    pub(super) archived: bool,
}

#[derive(Deserialize)]
pub(super) struct Compact {
    pub(super) session_id: String,
    pub(super) instruction: Option<String>,
}

#[derive(Deserialize)]
pub(super) struct Aside {
    pub(super) session_id: String,
    pub(super) content: String,
    pub(super) request_id: Option<String>,
}

#[derive(Deserialize)]
pub(super) struct ListWatch {
    pub(super) generation: u64,
    pub(super) token: String,
}

impl ListWatch {
    pub(super) fn validate(&self) -> HttpResult<()> {
        if self.generation == 0 {
            return Err(HttpError::validation(
                "Input should be greater than or equal to 1",
            ));
        }
        if self.generation > MAX_GENERATION {
            return Err(HttpError::validation(
                "Input should be less than or equal to 9007199254740991",
            ));
        }
        if self.token.len() != 32
            || !self
                .token
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        {
            return Err(HttpError::validation(
                "String should match pattern '^[a-f0-9]{32}$'",
            ));
        }
        Ok(())
    }
}

pub(super) fn context(session_id: String, request_id: Option<String>) -> RequestContext {
    RequestContext {
        session_id,
        request_id: request_id.unwrap_or_else(|| Uuid::new_v4().simple().to_string()),
        client_id: None,
    }
}

fn query(
    uri: &Uri,
) -> impl Iterator<Item = (std::borrow::Cow<'_, str>, std::borrow::Cow<'_, str>)> {
    url::form_urlencoded::parse(uri.query().unwrap_or_default().as_bytes())
}

pub(super) fn query_sid(uri: &Uri) -> HttpResult<String> {
    query(uri)
        .filter(|(name, _)| name == "session_id")
        .map(|(_, value)| value.into_owned())
        .last()
        .ok_or_else(|| HttpError::validation("Field required"))
}

pub(super) fn cache_limit(uri: &Uri) -> HttpResult<usize> {
    let raw = query(uri)
        .filter(|(name, _)| name == "limit")
        .map(|(_, value)| value)
        .last();
    let Some(raw) = raw else {
        return Ok(20);
    };
    let limit = parse_int_text(&raw).ok_or_else(|| {
        HttpError::validation(
            "Input should be a valid integer, unable to parse string as an integer",
        )
    })?;
    match limit {
        1..=200 => Ok(limit as usize),
        ..=0 => Err(HttpError::validation(
            "Input should be greater than or equal to 1",
        )),
        _ => Err(HttpError::validation(
            "Input should be less than or equal to 200",
        )),
    }
}

pub(super) fn status_name(status: SessionStatus) -> &'static str {
    match status {
        SessionStatus::Inactive => "inactive",
        SessionStatus::Idle => "idle",
        SessionStatus::Waiting => "waiting",
        SessionStatus::Working => "working",
    }
}

fn statuses(raw: &str) -> HttpResult<Vec<SessionStatus>> {
    let words: BTreeSet<_> = raw.split(',').map(python_trim).collect();
    if words.contains("") {
        return Err(HttpError::bad(
            "status filter must not contain empty values",
        ));
    }
    let mut unknown = Vec::new();
    let matched = words
        .into_iter()
        .filter_map(|word| match word {
            "idle" => Some(SessionStatus::Idle),
            "inactive" => Some(SessionStatus::Inactive),
            "waiting" => Some(SessionStatus::Waiting),
            "working" => Some(SessionStatus::Working),
            _ => {
                unknown.push(word);
                None
            }
        })
        .collect();
    if !unknown.is_empty() {
        return Err(HttpError::bad(format!(
            "unknown status filter value(s): {}; available: idle, inactive, waiting, working",
            unknown.join(", ")
        )));
    }
    Ok(matched)
}

fn parent(raw: &str) -> HttpResult<String> {
    if raw.is_empty()
        || raw.len() > 128
        || raw.starts_with('.')
        || raw.contains(['/', '\\'])
        || raw.contains("..")
        || raw.bytes().any(|byte| byte.is_ascii_control())
    {
        return Err(HttpError::bad(format!(
            "invalid parent filter: {} (expect non-empty UTF-8 encodable id, ≤ 128 bytes, no path separator / '..' / control char / leading '.')",
            quoted(raw)
        )));
    }
    Ok(raw.to_owned())
}

fn python_space(ch: char) -> bool {
    ch.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&ch)
}

fn python_trim(raw: &str) -> &str {
    raw.trim_matches(python_space)
}

fn quoted(raw: &str) -> String {
    let quote = if raw.contains('\'') && !raw.contains('"') {
        '"'
    } else {
        '\''
    };
    let mut repr = String::from(quote);
    for ch in raw.chars() {
        match ch {
            '\n' => repr.push_str("\\n"),
            '\r' => repr.push_str("\\r"),
            '\t' => repr.push_str("\\t"),
            '\\' => repr.push_str("\\\\"),
            ch if ch == quote => {
                repr.push('\\');
                repr.push(ch);
            }
            ch if u32::from(ch) <= 255
                && (ch.is_control() || (ch != ' ' && ch.is_whitespace())) =>
            {
                use std::fmt::Write;
                let _ = write!(repr, "\\x{:02x}", u32::from(ch));
            }
            ch => repr.push(ch),
        }
    }
    repr.push(quote);
    repr
}

fn tags(raw: &str) -> HttpResult<Vec<String>> {
    raw.split(',').map(|part| {
        let tag = python_trim(part);
        let length = tag.chars().count();
        let detail = if length == 0 {
            "invalid tag: '' (expect a non-empty string)".to_owned()
        } else if length > 64 {
            format!("invalid tag {}: too long ({length} > 64 chars)", quoted(tag))
        } else if tag.starts_with('-') {
            format!("invalid tag {}: must not start with '-'", quoted(tag))
        } else if let Some(ch) = tag.chars().find(|ch| python_space(*ch) || ch.is_control()) {
            format!("invalid tag {}: contains forbidden character {} (whitespace / comma / control characters are not allowed)", quoted(tag), quoted(&ch.to_string()))
        } else {
            return Ok(tag.to_owned());
        };
        Err(HttpError::bad(format!("tag filter: {detail}")))
    }).collect()
}

pub(super) fn list_filter(uri: &Uri) -> HttpResult<SessionListFilter> {
    let filters: Vec<_> = query(uri).collect();
    let values = |field| {
        filters
            .iter()
            .filter(move |(name, _)| name == field)
            .map(|(_, value)| value.as_ref())
    };
    for field in ["status", "tag", "parent"] {
        if values(field).count() > 1 {
            return Err(HttpError::bad(format!("{field} filter must be given once")));
        }
    }
    Ok(SessionListFilter {
        statuses: values("status").next().map(statuses).transpose()?,
        tags: values("tag")
            .next()
            .map(tags)
            .transpose()?
            .unwrap_or_default(),
        parent: values("parent").next().map(parent).transpose()?,
    })
}
