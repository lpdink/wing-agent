use std::{collections::BTreeSet, sync::LazyLock};

use chrono::{DateTime, FixedOffset, NaiveDate, SecondsFormat, Utc};
use regex::Regex;
use serde_json::Value;

use crate::boundary::{
    Document, ErrorKind, GatewayError, Result,
    json::{OwnedDocument, dispose, logical_key},
};

use super::analyzer::space;

pub(super) const SUMMARY_LIMIT: usize = 240;
pub(super) const CONTENT_LIMIT: usize = 8192;
pub(super) const SOURCES: [&str; 3] = ["explicit", "dream", "trace"];
pub(super) const BROWSE_FIELDS: [&str; 9] = [
    "sources",
    "session_id",
    "workspace",
    "model_name",
    "message_uuid",
    "since",
    "until",
    "limit",
    "offset",
];

pub(super) const ID_ERROR: &str = "id must be a positive integer up to 9223372036854775807.";

pub(super) fn invalid(detail: impl Into<String>) -> GatewayError {
    GatewayError::new(ErrorKind::InvalidInput, detail)
}

pub(super) fn valid_id(value: Value) -> Result<i64> {
    let id = value
        .as_i64()
        .filter(|&id| id > 0)
        .ok_or_else(|| invalid(ID_ERROR));
    dispose(value);
    id
}

pub(super) fn session_id(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 128
        && !value.starts_with('.')
        && !value.contains("..")
        && !value.contains(['/', '\\'])
        && !value.bytes().any(|byte| byte.is_ascii_control())
}

pub(super) fn check_text(field: &str, value: &str, limit: Option<usize>) -> Result<()> {
    if value.trim_matches(space).is_empty() || value.contains('\0') {
        return Err(invalid(format!(
            "{field} must be nonblank UTF-8 text without NUL."
        )));
    }
    if let Some(limit) = limit
        && value.chars().take(limit + 1).count() > limit
    {
        return Err(invalid(format!(
            "{field} exceeds {limit} characters. Shorten or split the input."
        )));
    }
    Ok(())
}

fn take_text(fields: &mut Document, key: &str, limit: Option<usize>) -> Result<Option<String>> {
    match fields.remove(key) {
        Some(Value::String(value)) => {
            check_text(key, &value, limit)?;
            Ok(Some(value))
        }
        Some(value) => {
            dispose(value);
            Err(invalid(format!(
                "{key} must be nonblank UTF-8 text without NUL."
            )))
        }
        None => Ok(None),
    }
}

fn unknown(fields: &Document, allowed: &[&str]) -> Result<()> {
    if let Some(key) = fields
        .keys()
        .map(|key| logical_key(key))
        .filter(|key| !allowed.contains(key))
        .min()
    {
        return Err(invalid(format!("Unknown memory argument: {key}.")));
    }
    Ok(())
}

#[derive(Default)]
pub(super) struct Origin {
    pub session_id: Option<String>,
    pub model_name: Option<String>,
    pub workspace: Option<String>,
}

impl Origin {
    fn parse(value: Value) -> Result<Self> {
        let Value::Object(fields) = value else {
            let is_null = value.is_null();
            dispose(value);
            return Err(invalid(if is_null {
                "Omit origin when unused."
            } else {
                "Use an origin with session_id and model_name."
            }));
        };
        let mut fields = OwnedDocument::from(fields);
        unknown(&fields, &["session_id", "model_name", "workspace"])?;
        let Some(session_id) = fields
            .get("session_id")
            .and_then(Value::as_str)
            .filter(|value| session_id(value))
            .map(str::to_owned)
        else {
            return Err(invalid("Invalid origin session_id."));
        };
        let model_name = take_text(&mut fields, "model_name", None)?
            .ok_or_else(|| invalid("model_name must be nonblank UTF-8 text without NUL."))?;
        Ok(Self {
            session_id: Some(session_id),
            model_name: Some(model_name),
            workspace: take_text(&mut fields, "workspace", None)?,
        })
    }
}

pub(super) enum Write {
    Create {
        summary: String,
        content: String,
        origin: Origin,
    },
    Update {
        id: i64,
        summary: Option<String>,
        content: Option<String>,
    },
    Delete(i64),
}

impl Write {
    pub fn parse(action: &str, fields: Document) -> Result<Self> {
        let mut fields = OwnedDocument::from(fields);
        unknown(&fields, &["id", "summary", "content", "origin"])?;
        match action {
            "create" => {
                if fields.contains_key("id")
                    || !fields.contains_key("summary")
                    || !fields.contains_key("content")
                {
                    return Err(invalid(
                        r#"Use MemoryWrite(action="create", summary="…", content="…")."#,
                    ));
                }
                let origin = fields
                    .remove("origin")
                    .map(Origin::parse)
                    .transpose()?
                    .unwrap_or_default();
                let summary = take_text(&mut fields, "summary", Some(SUMMARY_LIMIT))?.unwrap();
                let content = take_text(&mut fields, "content", Some(CONTENT_LIMIT))?.unwrap();
                Ok(Self::Create {
                    summary,
                    content,
                    origin,
                })
            }
            "update" => {
                let Some(id) = (!fields.contains_key("origin"))
                    .then(|| fields.remove("id"))
                    .flatten()
                else {
                    return Err(invalid(
                        r#"Use MemoryWrite(action="update", id=123, content="…")."#,
                    ));
                };
                let id = valid_id(id)?;
                if fields.is_empty() {
                    return Err(invalid(
                        r#"Supply summary or content, for example MemoryWrite(action="update", id=123, content="…")."#,
                    ));
                }
                let summary = take_text(&mut fields, "summary", Some(SUMMARY_LIMIT))?;
                let content = take_text(&mut fields, "content", Some(CONTENT_LIMIT))?;
                Ok(Self::Update {
                    id,
                    summary,
                    content,
                })
            }
            "delete" => {
                let Some(id) = (fields.len() == 1).then(|| fields.remove("id")).flatten() else {
                    return Err(invalid(r#"Use MemoryWrite(action="delete", id=123)."#));
                };
                Ok(Self::Delete(valid_id(id)?))
            }
            _ => Err(invalid(r#"Use action="create", "update" or "delete"."#)),
        }
    }
}

pub(super) enum Query {
    Get(i64),
    Browse(Browse),
}

pub(super) struct Browse {
    pub text: Option<String>,
    pub sources: BTreeSet<&'static str>,
    pub session_id: Option<String>,
    pub workspace: Option<String>,
    pub model_name: Option<String>,
    pub message_uuid: Option<String>,
    pub since: Option<i64>,
    pub until: Option<i64>,
    pub limit: i64,
    pub offset: i64,
}

impl Query {
    pub fn parse(fields: Document) -> Result<Self> {
        Self::parse_page(&mut OwnedDocument::from(fields), false, false)
    }

    pub(super) fn parse_page(
        fields: &mut Document,
        limit_overflow: bool,
        offset_overflow: bool,
    ) -> Result<Self> {
        if fields.contains_key("id") {
            if fields.len() != 1 {
                return Err(invalid(
                    "Use MemoryQuery(id=123) without any other arguments.",
                ));
            }
            return Ok(Self::Get(valid_id(fields.remove("id").unwrap())?));
        }
        let mut allowed = BROWSE_FIELDS.to_vec();
        allowed.push("text");
        unknown(fields, &allowed)?;
        if let Some((key, _)) = fields.iter().find(|(_, value)| value.is_null()) {
            return Err(invalid(format!("Omit {key} when unused.")));
        }
        let text = take_text(fields, "text", Some(512))?;
        let sources = match fields.get("sources") {
            None => SOURCES.into_iter().collect(),
            Some(Value::Array(values)) if !values.is_empty() => values
                .iter()
                .map(|value| {
                    SOURCES
                        .into_iter()
                        .find(|&source| value.as_str() == Some(source))
                        .ok_or_else(|| invalid("sources must contain explicit, dream or trace."))
                })
                .collect::<Result<_>>()?,
            Some(_) => return Err(invalid("sources must contain explicit, dream or trace.")),
        };
        let session_id = match fields.get("session_id") {
            Some(Value::String(value)) if session_id(value) => Some(value.clone()),
            None => None,
            Some(_) => return Err(invalid("Invalid session_id filter.")),
        };
        let workspace = take_text(fields, "workspace", None)?;
        let model_name = take_text(fields, "model_name", None)?;
        let message_uuid = take_text(fields, "message_uuid", None)?;
        let since = time_field(fields.get("since"), "since")?;
        let until = time_field(fields.get("until"), "until")?;
        if let (Some(since), Some(until)) = (since, until)
            && since >= until
        {
            return Err(invalid("since must be earlier than until."));
        }
        let limit = (!limit_overflow)
            .then(|| fields.get("limit").map_or(Some(5), Value::as_i64))
            .flatten()
            .filter(|n| (1..=100).contains(n))
            .ok_or_else(|| invalid("limit must be an integer from 1 to 100."))?;
        let offset = (!offset_overflow)
            .then(|| fields.get("offset").map_or(Some(0), Value::as_i64))
            .flatten()
            .filter(|&n| n >= 0)
            .ok_or_else(|| invalid("offset must be an integer from 0 to 9223372036854775807."))?;
        Ok(Self::Browse(Browse {
            text,
            sources,
            session_id,
            since,
            until,
            limit,
            offset,
            workspace,
            model_name,
            message_uuid,
        }))
    }
}

static STAMP: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
    r"\A([0-9]{4})-([0-9]{2})-([0-9]{2})T([0-9]{2}):([0-9]{2})(?::([0-9]{2})(?:[.,]([0-9]{1,6}))?)?(Z|[+-]([01][0-9]|2[0-3])(?::?([0-5][0-9]))?)\z"
).unwrap()
});

pub(super) fn timestamp(value: &str) -> Option<i64> {
    let captures = STAMP.captures(value)?;
    let number = |index| {
        captures
            .get(index)
            .map_or(0, |m| m.as_str().parse::<u32>().unwrap())
    };
    let year = number(1);
    let seconds = number(6);
    if year == 0 || seconds >= 60 {
        return None;
    }
    let micros = captures
        .get(7)
        .map_or(0, |m| number(7) * 10_u32.pow(6 - m.len() as u32));
    let local = NaiveDate::from_ymd_opt(year as i32, number(2), number(3))?.and_hms_micro_opt(
        number(4),
        number(5),
        seconds,
        micros,
    )?;
    let sign = if captures[8].starts_with('-') { -1 } else { 1 };
    let tz = FixedOffset::east_opt(sign * (number(9) * 3600 + number(10) * 60) as i32)?;
    Some(local.and_local_timezone(tz).single()?.timestamp_micros())
}

fn time_field(value: Option<&Value>, field: &str) -> Result<Option<i64>> {
    value
        .map(|value| {
            value.as_str().and_then(timestamp).ok_or_else(|| {
                invalid(format!(
                    "{field} is invalid. Use an ISO timestamp with Z or a UTC offset."
                ))
            })
        })
        .transpose()
}

pub(super) fn stamp(now: DateTime<Utc>) -> String {
    let precision = if now.timestamp_subsec_micros() == 0 {
        SecondsFormat::Secs
    } else {
        SecondsFormat::Micros
    };
    now.to_rfc3339_opts(precision, false)
}
