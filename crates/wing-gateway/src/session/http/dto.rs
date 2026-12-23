use std::collections::BTreeSet;

use axum::http::Uri;
use uuid::Uuid;

use super::wire::{HttpError, HttpResult};
use crate::{
    boundary::{
        config::AgentOverrides, message::RequestContext, session::SessionStatus, storage::MediaRef,
    },
    session::api::{CreateSession, SessionListFilter, SessionUpdate},
};

mod validation;
use validation::{Field, Issues};

const MAX_GENERATION: u64 = (1 << 53) - 1;

pub(super) use validation::{Input, decode};

// Every field is visited in protocol order, including after a sibling fails validation.
macro_rules! dto {
    ($name:ident { $($field:ident: $kind:ty $(= $default:expr)?),* $(,)? }) => {
        pub(super) struct $name { $(pub(super) $field: $kind,)* }

        impl Input for $name {
            fn read(field: Field<'_>, issues: &mut Issues) -> Option<Self> {
                let shape = field.object(issues)?;
                $(let $field = shape.field(stringify!($field));
                  let $field = dto!(@parse $field, issues $(, $default)?);)*
                Some(Self { $($field: $field?,)* })
            }
        }
    };
    (@parse $field:ident, $issues:ident, $default:expr) => {
        if $field.raw.is_none() { Some($default) } else { Input::read($field, $issues) }
    };
    (@parse $field:ident, $issues:ident) => { Input::read($field, $issues) };
}

pub(super) struct Create(pub(super) CreateSession);

dto!(CreateFields {
    template_name: Option<String>, workspace: Option<String>, agent: Option<Agent>,
    thinking: Option<bool>, backend: Option<String>, tags: Option<Vec<String>>,
    title: Option<String>, session_id: Option<String>, parent_session_id: Option<String>,
});

impl Input for Create {
    fn read(field: Field<'_>, issues: &mut Issues) -> Option<Self> {
        let dto = CreateFields::read(field, issues)?;
        Some(Self(CreateSession {
            template_name: dto.template_name,
            workspace: dto.workspace,
            agent: dto.agent.map(Into::into),
            thinking: dto.thinking,
            backend: dto.backend,
            tags: dto.tags.unwrap_or_default(),
            title: dto.title,
            session_id: dto.session_id,
            parent_session_id: dto.parent_session_id,
        }))
    }
}

dto!(Agent {
    model_id: Option<String>, system_prompt: Option<String>, append_system_prompt: Option<String>,
    tools: Option<Vec<String>>, max_turns: Option<i64>, effort: Option<String>, yolo: Option<bool>,
});

impl From<Agent> for AgentOverrides {
    fn from(dto: Agent) -> Self {
        Self {
            model_id: dto.model_id,
            system_prompt: dto.system_prompt,
            append_system_prompt: dto.append_system_prompt.and_then(|prompt| {
                let prompt = prompt
                    .trim_matches(|c: char| c.is_whitespace() || matches!(c, '\u{1c}'..='\u{1f}'));
                (!prompt.is_empty()).then(|| prompt.to_owned())
            }),
            tools: dto.tools,
            max_turns: dto.max_turns,
            effort: dto.effort,
            yolo: dto.yolo,
        }
    }
}

dto!(Resume { session_id: String, agent: Option<Agent> });
dto!(Fork {
    source_session_id: String,
    target_uuid: String
});
dto!(Subscribe { session_id: String, replay: bool = true, kinds: Option<BTreeSet<String>> });
dto!(Sid { session_id: String });
dto!(Send {
    session_id: String, content: MessageText, request_id: Option<String>, media: Option<Vec<Media>>,
    tool_call_id: Option<String>, origin_session_id: Option<String>,
});

pub(super) enum MessageText {
    Encodable(String),
    Unencodable,
}

impl Input for MessageText {
    fn read(field: Field<'_>, issues: &mut Issues) -> Option<Self> {
        let raw = field.required(issues)?.get();
        if !raw.starts_with('"') {
            return issues.invalid("Input should be a valid string");
        }
        Some(serde_json::from_str(raw).map_or(Self::Unencodable, Self::Encodable))
    }
}

dto!(Media { id: String, mime: String, bytes: i64, width: i64, height: i64, name: Option<MediaName> });

pub(super) struct MediaName(String);

impl Input for MediaName {
    fn read(field: Field<'_>, issues: &mut Issues) -> Option<Self> {
        let name = String::read(field, issues)?;
        if name.chars().count() > 255 {
            return issues.invalid("String should have at most 255 characters");
        }
        Some(Self(name))
    }
}

impl From<Media> for MediaRef {
    fn from(dto: Media) -> Self {
        Self {
            id: dto.id,
            mime: dto.mime,
            bytes: dto.bytes,
            width: dto.width,
            height: dto.height,
            name: dto.name.map(|name| name.0),
        }
    }
}

dto!(Update {
    session_id: String, model_id: Option<String>, agent: Option<String>, title: Option<String>,
    thinking: Option<bool>, reasoning_effort: Option<String>, yolo: Option<bool>,
    workspace: Option<String>, tools: Option<Vec<String>>,
});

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

dto!(Tag { session_id: String, add: Option<Vec<String>>, remove: Option<Vec<String>> });
dto!(Rewind {
    session_id: String,
    target_uuid: String
});
dto!(Archive {
    session_id: String,
    archived: bool = true
});
dto!(Compact { session_id: String, instruction: Option<String> });
dto!(Aside { session_id: String, content: String, request_id: Option<String> });
dto!(ListWatch {
    generation: u64,
    token: ListToken
});

pub(super) struct ListToken(pub(super) String);

impl Input for ListToken {
    fn read(field: Field<'_>, issues: &mut Issues) -> Option<Self> {
        let token = String::read(field, issues)?;
        if token.len() != 32
            || !token
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        {
            return issues.invalid("String should match pattern '^[a-f0-9]{32}$'");
        }
        Some(Self(token))
    }
}

impl Input for u64 {
    fn read(field: Field<'_>, issues: &mut Issues) -> Option<Self> {
        let raw = field.required(issues)?.get();
        let digits = raw.strip_prefix('-').unwrap_or(raw);
        if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
            return issues.invalid("Input should be a valid integer");
        }
        if raw.starts_with('-') || digits == "0" {
            return issues.invalid("Input should be greater than or equal to 1");
        }
        match digits.parse::<u64>() {
            Ok(value) if value <= MAX_GENERATION => Some(value),
            _ => issues.invalid("Input should be less than or equal to 9007199254740991"),
        }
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

pub(super) fn cache_query(uri: &Uri) -> HttpResult<(String, usize)> {
    let sid = query_sid(uri);
    let limit = cache_limit(uri);
    match (sid, limit) {
        (Ok(sid), Ok(limit)) => Ok((sid, limit)),
        (Err(_), Err(limit)) => Err(HttpError::validation(format!("Field required; {limit}"))),
        (Err(error), _) => Err(error),
        (_, Err(detail)) => Err(HttpError::validation(detail)),
    }
}

fn cache_limit(uri: &Uri) -> Result<usize, &'static str> {
    let raw = query(uri)
        .filter(|(name, _)| name == "limit")
        .map(|(_, value)| value)
        .last();
    let Some(raw) = raw else {
        return Ok(20);
    };
    let limit = validation::parse_int_text(&raw)
        .ok_or("Input should be a valid integer, unable to parse string as an integer")?;
    match limit {
        1..=200 => Ok(limit as usize),
        ..=0 => Err("Input should be greater than or equal to 1"),
        _ => Err("Input should be less than or equal to 200"),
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
