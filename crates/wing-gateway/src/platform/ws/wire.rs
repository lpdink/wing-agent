use std::{
    collections::HashMap,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
};

use serde::{Deserialize, Serialize, ser::SerializeMap};
use serde_json::{Value, json, value::RawValue};
use tokio_tungstenite::tungstenite::Utf8Bytes;

use crate::provider::token_count::{RECEIPT_KEYS, Reports, serialize_field_with};

use crate::boundary::{
    Document, ErrorKind, GatewayError, Result,
    event::{DELIVERY_FENCE, Event},
    json::{
        AsciiJson, DecodeError, JsonValue, OwnedDocument, PydanticValue, RawObject,
        nonempty_containers_within, websocket_text,
    },
    message::RequestContext,
    storage::MediaRef,
    tools::{RemoteCall, RemoteResult},
};

pub(super) use crate::boundary::json::SOFT_FRAME_BYTES;
pub(super) const HARD_FRAME_BYTES: usize = 16 * 1024 * 1024;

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
        WireEvent(event).serialize(serializer)
    }
}

struct WireEvent<'a>(&'a Event);

impl Serialize for WireEvent<'_> {
    fn serialize<S: serde::Serializer>(
        &self,
        serializer: S,
    ) -> std::result::Result<S::Ok, S::Error> {
        let event = self.0;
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
                if (event.kind == "compact_done" && RECEIPT_KEYS.contains(&name.as_str()))
                    || (event.kind == "notice" && name == "max_attempts")
                {
                    serialize_field_with(&mut map, name, value, AsciiJson::Spaced)?;
                } else if event.kind == "notice"
                    && name == "retry_in_s"
                    && let Some(literal @ ("-Infinity" | "Infinity")) = value.as_str()
                {
                    let fragment = if literal.starts_with('-') {
                        "-1e999"
                    } else {
                        "1e999"
                    };
                    let raw = RawValue::from_string(fragment.to_owned())
                        .map_err(serde::ser::Error::custom)?;
                    map.serialize_entry(name, &raw)?;
                } else if event.kind == "sync_session"
                    && name == "events"
                    && let Some(events) = value.as_array()
                {
                    map.serialize_entry(name, &Reports(events, AsciiJson::Spaced))?;
                } else if matches!(
                    event.kind.as_str(),
                    "sync_session" | "session_history_refreshed"
                ) {
                    map.serialize_entry(name, &PydanticValue(value, AsciiJson::Spaced))?;
                } else {
                    map.serialize_entry(name, &JsonValue(value, AsciiJson::Spaced))?;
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

fn serialization(error: serde_json::Error) -> GatewayError {
    GatewayError {
        kind: ErrorKind::Internal,
        detail: "WebSocket JSON serialization failed".into(),
        source: Some(error.into()),
    }
}

pub(super) struct Frames {
    pub(super) texts: Vec<Utf8Bytes>,
    pub(super) bytes: usize,
    chunked: AtomicBool,
}

impl Frames {
    pub(super) fn new(texts: Vec<Utf8Bytes>) -> Arc<Self> {
        let bytes = texts.iter().map(|frame| frame.len()).sum();
        Arc::new(Self {
            texts,
            bytes,
            chunked: AtomicBool::new(false),
        })
    }

    pub(super) fn first_split(&self) -> bool {
        self.texts.len() > 1 && !self.chunked.swap(true, Ordering::Relaxed)
    }
}

pub(super) fn event_frames(payload: &Payload, frame_bytes: usize) -> Result<Arc<Frames>> {
    let encode = || encode(payload, frame_bytes).map(Frames::new);
    // The synchronous EventSink must return the actual publication result.
    if tokio::runtime::Handle::try_current()
        .is_ok_and(|handle| handle.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread)
    {
        tokio::task::block_in_place(encode)
    } else {
        encode()
    }
}

pub(super) fn direct_frame(document: &Document) -> Result<Utf8Bytes> {
    serde_json::to_string(document)
        .map(Into::into)
        .map_err(serialization)
}

pub(super) fn tool_frame(call: &RemoteCall) -> Result<Utf8Bytes> {
    // Pydantic's ToolCallRequest.model_dump_json permits 254 nonempty containers per argument.
    if !call
        .arguments
        .values()
        .all(|value| nonempty_containers_within(value, 254))
    {
        return Err(GatewayError::new(
            ErrorKind::Unavailable,
            "maximum remote tool arguments serialization depth exceeded",
        ));
    }
    #[derive(Serialize)]
    struct Request<'a> {
        #[serde(rename = "type")]
        kind: &'static str,
        call_id: &'a str,
        name: &'a str,
        arguments: &'a OwnedDocument,
    }
    serde_json::to_string(&Request {
        kind: "tool_call_request",
        call_id: &call.call_id,
        name: &call.name,
        arguments: &call.arguments,
    })
    .map(Into::into)
    .map_err(serialization)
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

pub(super) fn encode(payload: &Payload, frame_bytes: usize) -> Result<Vec<Utf8Bytes>> {
    frame_text(payload.kind(), encode_text(payload)?, frame_bytes)
}

pub(super) fn encode_live(event: &Event, frame_bytes: usize) -> Result<Arc<Frames>> {
    let text = serialize_text(&WireEvent(event), event_formatter(event))?;
    frame_text(&event.kind, text, frame_bytes).map(Frames::new)
}

pub(super) fn encode_text(payload: &Payload) -> Result<String> {
    serialize_text(
        payload,
        match payload {
            Payload::Event(event) => event_formatter(event),
            Payload::Document(_) => AsciiJson::Compact,
        },
    )
}

fn event_formatter(event: &Event) -> AsciiJson {
    if event.kind == "notice" {
        AsciiJson::RetryNotice
    } else {
        AsciiJson::Spaced
    }
}

fn serialize_text(payload: &impl Serialize, format: AsciiJson) -> Result<String> {
    let mut buffer = Vec::new();
    payload
        .serialize(&mut serde_json::Serializer::with_formatter(
            &mut buffer,
            format,
        ))
        .map_err(serialization)?;
    Ok(String::from_utf8(buffer).expect("JSON serializer emits UTF-8"))
}

pub(super) fn frame_text(kind: &str, text: String, frame_bytes: usize) -> Result<Vec<Utf8Bytes>> {
    if text.len() <= frame_bytes {
        return Ok(vec![text.into()]);
    }
    static CHUNK_IDS: AtomicU64 = AtomicU64::new(1);
    let id = CHUNK_IDS.fetch_add(1, Ordering::Relaxed).to_string();
    let envelope = Chunk {
        kind: "_chunk",
        id: &id,
        index: 0,
        count: 0,
        of_type: kind,
        data: "",
    };
    let base_overhead = serde_json::to_vec(&envelope).map_err(serialization)?.len();
    let overhead = |count: usize| {
        let digits = |value: usize| value.checked_ilog10().unwrap_or(0) as usize;
        base_overhead + digits(count - 1) + digits(count)
    };
    let mut reserve = overhead(text.len() / frame_bytes.max(1) + 2);
    let pieces = loop {
        let Some(budget) = frame_bytes.checked_sub(reserve).filter(|&bytes| bytes >= 6) else {
            return Ok(vec![text.into()]);
        };
        let pieces = split_text(&text, budget);
        let needed = overhead(pieces.len());
        if needed <= reserve {
            break pieces;
        }
        reserve = needed;
    };
    let count = pieces.len();
    let mut frames = Vec::with_capacity(count);
    for (index, data) in pieces.into_iter().enumerate() {
        let frame = serde_json::to_string(&Chunk {
            index,
            count,
            data,
            ..envelope
        })
        .map_err(serialization)?;
        frames.push(frame.into());
    }
    Ok(frames)
}

fn split_text(text: &str, budget: usize) -> Vec<&str> {
    let mut pieces = Vec::new();
    let mut start = 0;
    while start < text.len() {
        let mut end = (start + budget).min(text.len());
        loop {
            while !text.is_char_boundary(end) {
                end -= 1;
            }
            let span = end - start;
            let escaped = memchr::memchr2_iter(b'"', b'\\', &text.as_bytes()[start..end]).count();
            let used = span + escaped;
            if used <= budget {
                break;
            }
            end = start + ((span as u64 * budget as u64) / used as u64) as usize;
        }
        pieces.push(&text[start..end]);
        start = end;
    }
    pieces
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
    RuntimeLimit(&'static str),
    Invalid(String),
    ToolOnly,
    ToolResult(RemoteResult),
    Request {
        request: ClientRequest,
        valid_content: bool,
    },
}

pub(super) fn decode(text: &str, tool_only: bool) -> Inbound {
    let text = match websocket_text(text) {
        Ok(text) => text,
        Err(DecodeError::IntegerLimit) => {
            return Inbound::RuntimeLimit("WebSocket JSON integer conversion limit exceeded");
        }
        Err(DecodeError::DepthLimit) => {
            return Inbound::RuntimeLimit("WebSocket JSON nesting depth limit exceeded");
        }
        Err(DecodeError::Syntax | DecodeError::Encoding) => return Inbound::Malformed,
    };
    let Ok(RawObject(fields)) = serde_json::from_str(&text) else {
        return if tool_only {
            Inbound::ToolOnly
        } else {
            Inbound::Invalid("invalid client request frame".into())
        };
    };
    if fields.contains_key("call_id") {
        let result = decode_fields(&fields, &["type", "call_id", "result", "is_error"])
            .and_then(|fields| serde_json::from_value::<ToolResult>(Value::Object(fields)));
        return match result {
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
    // Raw values let the decoder skip unrelated fields without traversing them as Value trees.
    const REQUEST_FIELDS: &[&str] = &[
        "session_id",
        "request_id",
        "tool_call_id",
        "origin_session_id",
    ];
    let Ok(mut request) = decode_fields(&fields, REQUEST_FIELDS) else {
        return Inbound::Invalid("invalid client request frame".into());
    };
    if let Some(media) = fields.get("media") {
        let media =
            serde_json::from_str::<Option<Vec<RawObject<'_>>>>(media.get()).and_then(|items| {
                items
                    .map(|items| {
                        items
                            .iter()
                            .map(|RawObject(fields)| {
                                decode_fields(
                                    fields,
                                    &["id", "mime", "bytes", "width", "height", "name"],
                                )
                                .map(Value::Object)
                            })
                            .collect::<serde_json::Result<Vec<_>>>()
                    })
                    .transpose()
            });
        match media {
            Ok(Some(items)) => {
                request.insert("media".into(), Value::Array(items));
            }
            Ok(None) => {}
            Err(_) => return Inbound::Invalid("invalid client request frame".into()),
        }
    }
    let valid_content = match fields.get("content") {
        Some(content) => match serde_json::from_str(content.get()) {
            Ok(value) => {
                request.insert("content".into(), value);
                true
            }
            Err(_) if content.get().starts_with('"') => {
                request.insert("content".into(), "".into());
                false
            }
            Err(_) => {
                return Inbound::Invalid(
                    "invalid client request frame: content must be a string".into(),
                );
            }
        },
        None => true,
    };
    client_request(Value::Object(request), valid_content)
}

fn decode_fields(
    fields: &HashMap<String, &RawValue>,
    names: &[&str],
) -> serde_json::Result<Document> {
    names
        .iter()
        .filter_map(|&name| {
            fields
                .get(name)
                .map(|value| serde_json::from_str(value.get()).map(|value| (name.into(), value)))
        })
        .collect()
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

#[cfg(test)]
mod tests;
