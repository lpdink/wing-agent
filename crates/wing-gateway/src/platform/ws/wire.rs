use std::{
    collections::HashMap,
    io::{self, Write},
};

use serde::{Deserialize, Serialize, ser::SerializeMap};
use serde_json::{Value, json, value::RawValue};
use tokio_tungstenite::tungstenite::Utf8Bytes;

use crate::provider::token_count::{RECEIPT_KEYS, Reports, serialize_field};

use crate::boundary::{
    Document, ErrorKind, GatewayError, Result,
    event::{DELIVERY_FENCE, Event, WS_EVENT_BYTES},
    message::RequestContext,
    storage::MediaRef,
    tools::RemoteResult,
};

pub(super) const HARD_FRAME_BYTES: usize = 16 * 1024 * 1024;
const MAX_FIELDS: usize = 512 * 1024;

pub(super) fn opaque_id() -> String {
    uuid::Uuid::new_v4().simple().to_string()
}

pub(super) enum Payload {
    Event(Event),
    Document(Document),
}

impl Payload {
    pub(super) fn kind(&self) -> &str {
        match self {
            Self::Event(event) => &event.kind,
            Self::Document(fields) => fields.get("type").and_then(Value::as_str).unwrap_or(""),
        }
    }

    pub(super) fn delivery_id(&self) -> Option<&str> {
        match self {
            Self::Event(event) => event.fields.get(DELIVERY_FENCE).and_then(Value::as_str),
            Self::Document(_) => None,
        }
    }

    pub(super) fn is_counted_event(&self) -> bool {
        !matches!(self.kind(), "connected" | "tool_call_request")
    }

    // Account for queued JSON before copying or serializing any strings.
    pub(super) fn queued_bytes(&self, limit: usize) -> Result<usize> {
        let (fields, mut bytes) = match self {
            Self::Document(fields) => (fields, 128),
            Self::Event(event) => (
                &event.fields,
                128 + event.kind.len()
                    + event.request_id.len()
                    + event.session_id.as_ref().map_or(0, String::len)
                    + event.uuid.as_ref().map_or(0, String::len),
            ),
        };
        let mut nodes = 0;
        for (key, value) in fields {
            bytes += key.len() + 32;
            measure(value, &mut bytes, &mut nodes, limit, 0)?;
        }
        if bytes > limit {
            return Err(oversize());
        }
        Ok(bytes)
    }
}

fn measure(
    value: &Value,
    bytes: &mut usize,
    nodes: &mut usize,
    limit: usize,
    depth: usize,
) -> Result<()> {
    *nodes += 1;
    *bytes += 32 + value.as_str().map_or(0, str::len);
    if *nodes > MAX_FIELDS || *bytes > limit || depth > 128 {
        return Err(oversize());
    }
    match value {
        Value::Array(items) => {
            for item in items {
                measure(item, bytes, nodes, limit, depth + 1)?;
            }
        }
        Value::Object(items) => {
            for (key, item) in items {
                *bytes += key.len() + 32;
                measure(item, bytes, nodes, limit, depth + 1)?;
            }
        }
        _ => {}
    }
    Ok(())
}

impl Serialize for Payload {
    fn serialize<S: serde::Serializer>(
        &self,
        serializer: S,
    ) -> std::result::Result<S::Ok, S::Error> {
        let event = match self {
            Self::Document(fields) => return fields.serialize(serializer),
            Self::Event(event) => event,
        };
        let mut map = serializer.serialize_map(None)?;
        map.serialize_entry("type", &event.kind)?;
        let stamp = event.created_at;
        let format = if stamp.and_utc().timestamp_subsec_micros() == 0 {
            "%Y-%m-%dT%H:%M:%S"
        } else {
            "%Y-%m-%dT%H:%M:%S%.6f"
        };
        map.serialize_entry("created_at", &stamp.format(format).to_string())?;
        map.serialize_entry("request_id", &event.request_id)?;
        if let Some(id) = &event.session_id {
            map.serialize_entry("session_id", id)?;
        }
        if let Some(id) = &event.uuid {
            map.serialize_entry("uuid", id)?;
        }
        for (name, value) in &event.fields {
            if !value.is_null()
                && !matches!(
                    name.as_str(),
                    "type"
                        | "created_at"
                        | "request_id"
                        | "session_id"
                        | "uuid"
                        | "role"
                        | "target"
                        | "parent_uuid"
                        | "unzip_last_uuid"
                        | DELIVERY_FENCE
                )
            {
                if event.kind == "compact_done" && RECEIPT_KEYS.contains(&name.as_str()) {
                    serialize_field(&mut map, name, value)?;
                } else if event.kind == "sync_session"
                    && name == "events"
                    && let Some(events) = value.as_array()
                {
                    map.serialize_entry(name, &Reports(events))?;
                } else {
                    map.serialize_entry(name, value)?;
                }
            }
        }
        map.end()
    }
}

pub(super) fn error_frame(
    context: Option<&RequestContext>,
    status: u16,
    message: String,
) -> Payload {
    coded_error_frame(context, status, message, None)
}

pub(super) fn coded_error_frame(
    context: Option<&RequestContext>,
    status: u16,
    message: String,
    code: Option<&str>,
) -> Payload {
    let mut fields = Document::from_iter([
        ("message".into(), json!(message)),
        ("status_code".into(), json!(status)),
    ]);
    if let Some(code) = code {
        fields.insert("error_code".into(), code.into());
    }
    Payload::Event(Event {
        kind: "error".into(),
        session_id: context.map(|ctx| ctx.session_id.clone()),
        request_id: context.map_or_else(opaque_id, |ctx| ctx.request_id.clone()),
        created_at: chrono::Local::now().naive_local(),
        uuid: None,
        fields,
    })
}

struct Capped {
    bytes: Vec<u8>,
    limit: usize,
}

impl Write for Capped {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.len() > self.limit - self.bytes.len() {
            return Err(io::Error::other("WebSocket payload exceeds byte limit"));
        }
        self.bytes.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn oversize() -> GatewayError {
    GatewayError::new(
        ErrorKind::Overloaded,
        "WebSocket payload exceeds transport limits",
    )
}

#[derive(Serialize)]
struct Chunk<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    id: &'a str,
    index: usize,
    count: usize,
    of_type: &'a str,
    data: &'a str,
}

pub(super) fn encode(
    payload: &Payload,
    frame_bytes: usize,
    total_bytes: usize,
    single: bool,
) -> Result<Vec<Utf8Bytes>> {
    let limit = if single {
        HARD_FRAME_BYTES
    } else {
        WS_EVENT_BYTES
    };
    let mut buffer = Capped {
        bytes: Vec::new(),
        limit: limit.min(total_bytes),
    };
    serde_json::to_writer(&mut buffer, payload).map_err(|_| oversize())?;
    let text = String::from_utf8(buffer.bytes).expect("JSON serializer emits UTF-8");
    if single || text.len() <= frame_bytes {
        return Ok(vec![text.into()]);
    }
    let id = opaque_id();
    let envelope = Chunk {
        kind: "_chunk",
        id: &id,
        index: usize::MAX,
        count: usize::MAX,
        of_type: payload.kind(),
        data: "",
    };
    let overhead = serde_json::to_vec(&envelope).map_err(|_| oversize())?.len();
    let budget = frame_bytes
        .checked_sub(overhead)
        .filter(|bytes| *bytes >= 6)
        .ok_or_else(oversize)?;
    let mut pieces = Vec::new();
    let mut start = 0;
    let mut size = 0;
    for (offset, ch) in text.char_indices() {
        let bytes = match ch {
            '"' | '\\' | '\t' | '\r' | '\n' | '\u{08}' | '\u{0c}' => 2,
            '\0'..='\u{1f}' => 6,
            _ => ch.len_utf8(),
        };
        if size + bytes > budget {
            pieces.push(&text[start..offset]);
            if pieces.len() >= 1024 {
                return Err(oversize());
            }
            start = offset;
            size = 0;
        }
        size += bytes;
    }
    pieces.push(&text[start..]);
    let count = pieces.len();
    let mut frames = Vec::with_capacity(count);
    let mut remaining = total_bytes;
    for (index, data) in pieces.into_iter().enumerate() {
        let frame = serde_json::to_string(&Chunk {
            index,
            count,
            data,
            ..envelope
        })
        .map_err(|_| oversize())?;
        remaining = remaining.checked_sub(frame.len()).ok_or_else(oversize)?;
        frames.push(frame.into());
    }
    Ok(frames)
}

#[derive(Deserialize)]
pub(super) struct ClientRequest {
    #[serde(default = "opaque_id")]
    pub request_id: String,
    pub session_id: String,
    pub content: String,
    #[serde(default, deserialize_with = "media_refs")]
    pub media: Option<Vec<MediaRef>>,
    pub tool_call_id: Option<String>,
    pub origin_session_id: Option<String>,
}

fn media_refs<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<Option<Vec<MediaRef>>, D::Error> {
    let Some(mut refs) = Option::<Vec<Document>>::deserialize(deserializer)? else {
        return Ok(None);
    };
    refs.iter_mut().try_for_each(|fields| {
        for name in ["bytes", "width", "height"] {
            if let Some(value) = fields.get_mut(name) {
                let number = media_integer(value)
                    .ok_or_else(|| serde::de::Error::custom("invalid media integer"))?;
                *value = number.into();
            }
        }
        Ok(())
    })?;
    refs.into_iter()
        .map(|fields| serde_json::from_value(Value::Object(fields)))
        .collect::<std::result::Result<Vec<_>, _>>()
        .map(Some)
        .map_err(serde::de::Error::custom)
}

fn media_integer(value: &Value) -> Option<i64> {
    match value {
        Value::Number(number) => number.as_i64().or_else(|| {
            let number = number.as_f64()?;
            let limit = -(i64::MIN as f64);
            (number.fract() == 0.0 && (-limit..limit).contains(&number)).then_some(number as i64)
        }),
        Value::Bool(value) => Some(i64::from(*value)),
        Value::String(value) => {
            let value = value.trim();
            let bytes = value.as_bytes();
            if bytes.iter().enumerate().any(|(index, byte)| {
                *byte == b'_'
                    && (index == 0
                        || !bytes[index - 1].is_ascii_digit()
                        || !bytes.get(index + 1).is_some_and(u8::is_ascii_digit))
            }) {
                return None;
            }
            let value = value.replace('_', "");
            let (whole, fraction) = value.split_once('.').unwrap_or((&value, ""));
            fraction
                .bytes()
                .all(|byte| byte == b'0')
                .then(|| whole.parse().ok())
                .flatten()
        }
        _ => None,
    }
}

#[derive(Deserialize)]
struct ToolResult {
    #[serde(rename = "type", default)]
    kind: ToolResultKind,
    call_id: String,
    #[serde(default)]
    result: String,
    #[serde(default, deserialize_with = "tool_error_flag")]
    is_error: bool,
}

#[derive(Default, Deserialize)]
enum ToolResultKind {
    #[default]
    #[serde(rename = "tool_call_result")]
    Result,
}

fn tool_error_flag<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<bool, D::Error> {
    let value = Value::deserialize(deserializer)?;
    match value {
        Value::Bool(value) => return Ok(value),
        Value::Number(value) => match value.as_f64() {
            Some(0.0) => return Ok(false),
            Some(1.0) => return Ok(true),
            _ => {}
        },
        Value::String(value) => match value.to_ascii_lowercase().as_str() {
            "1" | "on" | "t" | "true" | "y" | "yes" => return Ok(true),
            "0" | "off" | "f" | "false" | "n" | "no" => return Ok(false),
            _ => {}
        },
        _ => {}
    }
    Err(serde::de::Error::custom("invalid tool result error flag"))
}

pub(super) enum Inbound {
    Malformed,
    Invalid(String),
    ToolOnly,
    ToolResult(RemoteResult),
    Request {
        request: ClientRequest,
        valid_content: bool,
    },
}

pub(super) fn decode(text: &str, tool_only: bool) -> Inbound {
    let payload: Value = match serde_json::from_str(text) {
        Ok(payload) => payload,
        Err(_) => return decode_escaped_content(text, tool_only),
    };
    if payload
        .as_object()
        .is_some_and(|fields| fields.contains_key("call_id"))
    {
        return match serde_json::from_value::<ToolResult>(payload) {
            Ok(ToolResult {
                kind: ToolResultKind::Result,
                call_id,
                result,
                is_error,
            }) => Inbound::ToolResult(RemoteResult {
                call_id,
                result,
                is_error,
            }),
            Err(_) => Inbound::Invalid("invalid tool_call_result frame".into()),
        };
    }
    if tool_only {
        return Inbound::ToolOnly;
    }
    client_request(payload, true)
}

fn decode_escaped_content(text: &str, tool_only: bool) -> Inbound {
    let Ok(mut raw) = serde_json::from_str::<HashMap<String, &RawValue>>(text) else {
        return Inbound::Malformed;
    };
    if raw.contains_key("call_id") {
        return Inbound::Invalid("invalid tool_call_result frame".into());
    }
    if tool_only {
        return Inbound::ToolOnly;
    }
    let Some(content) = raw.remove("content") else {
        return Inbound::Invalid("invalid client request frame".into());
    };
    if !content.get().starts_with('"') || serde_json::from_str::<String>(content.get()).is_ok() {
        return Inbound::Invalid("invalid client request frame".into());
    }
    // Raw JSON validates the escapes without requiring a Unicode scalar for each code unit.
    let mut fields = Document::new();
    for (key, value) in raw {
        let Ok(value) = serde_json::from_str(value.get()) else {
            return Inbound::Invalid("invalid client request frame".into());
        };
        fields.insert(key, value);
    }
    fields.insert("content".into(), "".into());
    client_request(Value::Object(fields), false)
}

fn client_request(payload: Value, valid_content: bool) -> Inbound {
    if payload
        .get("content")
        .is_some_and(|content| !content.is_string())
    {
        return Inbound::Invalid("invalid client request frame: content must be a string".into());
    }
    match serde_json::from_value::<ClientRequest>(payload) {
        Ok(request)
            if request.media.iter().flatten().all(|media| {
                media
                    .name
                    .as_ref()
                    .is_none_or(|name| name.chars().take(256).count() <= 255)
            }) =>
        {
            Inbound::Request {
                request,
                valid_content,
            }
        }
        _ => Inbound::Invalid("invalid client request frame".into()),
    }
}
