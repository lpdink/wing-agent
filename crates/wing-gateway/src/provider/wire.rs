use std::{collections::HashMap, io};

use base64::{Engine, engine::general_purpose::STANDARD};
use serde_json::{Value, json};

use crate::boundary::{
    Document, ErrorKind, GatewayError, Result,
    config::{ProviderConfig, ProviderProtocol},
    model::{CachePart, ContentBlock, ModelContent, ToolDefinition},
    provider::ModelRequest,
};

use super::{
    MAX_REQUEST_BYTES,
    fingerprint::{part, python_json},
    media::{FOLLOWUP_GUIDE, MediaSlot, image_block},
};

pub(super) struct Payload {
    pub(super) body: bytes::Bytes,
    pub(super) parts: Vec<CachePart>,
    pub(super) thinking_beta: bool,
    pub(super) message_count: usize,
}

fn text_block(text: impl Into<String>) -> Value {
    json!({"type":"text", "text":text.into()})
}

fn attribution(text: &str, origin: Option<&str>) -> String {
    let Some(origin) = origin else {
        return text.into();
    };
    static UNSAFE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"[\p{Cc}\p{Cf}\p{Zl}\p{Zp}]").expect("valid Unicode categories")
    });
    let safe = UNSAFE.replace_all(origin, |part: &regex::Captures<'_>| {
        match part[0].chars().next().expect("matched character") {
            '\n' => "\\n".into(),
            '\r' => "\\r".into(),
            '\t' => "\\t".into(),
            ch if ch as u32 <= 0xff => format!("\\x{:02x}", ch as u32),
            ch if ch as u32 <= 0xffff => format!("\\u{:04x}", ch as u32),
            ch => format!("\\U{:08x}", ch as u32),
        }
    });
    format!("[wing] comes from wing session: {safe}\n\n{text}")
}

fn tool_definition(tool: &ToolDefinition, anthropic: bool) -> Result<Value> {
    let mut properties = Document::new();
    let mut required = Vec::new();
    for param in &tool.params {
        let (Some(name), Some(kind)) = (
            param.get("name").and_then(Value::as_str),
            param.get("type").and_then(Value::as_str),
        ) else {
            return Err(GatewayError::new(
                ErrorKind::InvalidInput,
                "model tool parameter is missing its name or type",
            ));
        };
        let mut schema = json!({"type":kind});
        if let Some(description) = param
            .get("description")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            schema["description"] = json!(description);
        }
        if let Some(values) = param
            .get("enum")
            .and_then(Value::as_array)
            .filter(|values| !values.is_empty())
        {
            schema["enum"] = json!(values);
        }
        let default = param.get("default").filter(|default| !default.is_null());
        if let Some(default) = default {
            schema["default"] = default.clone();
        }
        if kind == "array"
            && let Some(items) = param.get("items")
        {
            if let Some(kind) = items.as_str().filter(|kind| !kind.is_empty()) {
                schema["items"] = json!({"type":kind});
            } else if items.as_object().is_some_and(|fields| !fields.is_empty()) {
                schema["items"] = items.clone();
            }
        }
        if param
            .get("required")
            .and_then(Value::as_bool)
            .unwrap_or(default.is_none())
        {
            required.push(name);
        }
        properties.insert(name.into(), schema);
    }
    let mut schema = json!({"type":"object", "properties":properties, "required":required});
    if tool.strict_args {
        schema["additionalProperties"] = json!(false);
    }
    let name = tool.effective_llm_name();
    Ok(if anthropic {
        json!({"name":name, "description":tool.description, "input_schema":schema})
    } else {
        json!({"type":"function", "function":{"name":name, "description":tool.description, "parameters":schema}})
    })
}

fn assistant(blocks: &[ContentBlock], anthropic: bool) -> Value {
    if anthropic {
        let content: Vec<_> = blocks.iter().filter_map(|block| match block {
            ContentBlock::Text(text) if !text.is_empty() => Some(text_block(text)),
            ContentBlock::Thinking { signature, redacted: true, .. } => Some(json!({"type":"redacted_thinking", "data":signature.as_deref().unwrap_or("")})),
            ContentBlock::Thinking { text, signature, .. } if !text.trim().is_empty() || signature.as_ref().is_some_and(|s| !s.is_empty()) => Some(json!({"type":"thinking", "thinking":text, "signature":signature.as_deref().unwrap_or("")})),
            ContentBlock::ToolUse(call) => Some(json!({"type":"tool_use", "id":call.id, "name":call.name, "input":call.arguments})),
            _ => None,
        }).collect();
        return json!({"role":"assistant", "content":content});
    }
    let mut content = String::new();
    let mut reasoning = String::new();
    let mut tools = Vec::new();
    for block in blocks {
        match block {
            ContentBlock::Text(text) => content.push_str(text),
            ContentBlock::Thinking { text, redacted: false, .. } => reasoning.push_str(text),
            ContentBlock::Thinking { .. } => (),
            ContentBlock::ToolUse(call) => tools.push(json!({"id":call.id, "type":"function", "function":{
                "name":call.name, "arguments":python_json(&Value::Object(call.arguments.clone()), false),
            }})),
        }
    }
    let mut wire = json!({"role":"assistant", "content":content});
    if !reasoning.is_empty() {
        wire["reasoning_content"] = json!(reasoning);
    }
    if !tools.is_empty() {
        wire["tool_calls"] = json!(tools);
    }
    wire
}

fn message(projected: &ModelContent, extra: Vec<Value>, anthropic: bool) -> (&'static str, Value) {
    match projected {
        ModelContent::System(text) => ("system", json!({"role":"system", "content":text})),
        ModelContent::Assistant(blocks) => ("assistant", assistant(blocks, anthropic)),
        ModelContent::User {
            text,
            origin_session_id,
            ..
        } => {
            let text = attribution(text, origin_session_id.as_deref());
            (
                "user",
                json!({"role":"user", "content":content(text, extra, anthropic)}),
            )
        }
        ModelContent::Tool {
            tool_call_id, text, ..
        } => {
            let content = content(text.clone(), extra, false);
            let wire = if anthropic {
                json!({"role":"user", "content":[{"type":"tool_result", "tool_use_id":tool_call_id, "content":content}]})
            } else {
                let mut wire = json!({"role":"tool", "content":content});
                if !tool_call_id.is_empty() {
                    wire["tool_call_id"] = json!(tool_call_id);
                }
                wire
            };
            ("tool", wire)
        }
    }
}

fn content(text: String, extra: Vec<Value>, array: bool) -> Value {
    if extra.is_empty() && !array {
        return json!(text);
    }
    Value::Array(
        (!text.is_empty())
            .then(|| text_block(text))
            .into_iter()
            .chain(extra)
            .collect(),
    )
}

fn append_message(messages: &mut Vec<Value>, wire: Value, anthropic: bool) {
    if anthropic
        && let Some(previous) = messages.last_mut()
        && previous["role"] == wire["role"]
    {
        let mut wire = wire;
        previous["content"]
            .as_array_mut()
            .expect("Anthropic content array")
            .append(
                wire["content"]
                    .as_array_mut()
                    .expect("Anthropic content array"),
            );
    } else {
        messages.push(wire);
    }
}

fn flush_images(messages: &mut Vec<Value>, pending: &mut Vec<Value>, anthropic: bool) {
    if !pending.is_empty() {
        let mut content = vec![text_block(FOLLOWUP_GUIDE)];
        content.append(pending);
        append_message(
            messages,
            json!({"role":"user", "content":content}),
            anthropic,
        );
    }
}

fn mark_last(messages: &mut [Value]) {
    let Some(last) = messages.last_mut() else {
        return;
    };
    let content = &mut last["content"];
    if let Some(text) = content.as_str() {
        *content = json!([{"type":"text", "text":text}]);
    }
    if let Some(block) = content.as_array_mut().and_then(|blocks| {
        blocks
            .iter_mut()
            .rev()
            .find(|blk| !matches!(blk["type"].as_str(), Some("image" | "image_url")))
    }) {
        block["cache_control"] = json!({"type":"ephemeral"});
    }
}

fn apply_options(
    body: &mut Document,
    request: &ModelRequest,
    config: &ProviderConfig,
    anthropic: bool,
) -> bool {
    let mut extra = config
        .options
        .get("extra_body")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let mut beta = false;
    if anthropic {
        let configured = extra
            .get("thinking")
            .is_some_and(|thinking| thinking["type"] == "enabled");
        beta = request.thinking.unwrap_or(configured);
        if let Some(enabled) = request.thinking {
            let mut thinking = extra
                .get("thinking")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            thinking.insert(
                "type".into(),
                json!(if enabled { "enabled" } else { "disabled" }),
            );
            if enabled {
                thinking.entry("budget_tokens").or_insert(json!(4096));
            }
            extra.insert("thinking".into(), Value::Object(thinking));
        }
        if let Some(thinking) = extra.get_mut("thinking").and_then(Value::as_object_mut)
            && thinking.get("type").and_then(Value::as_str) != Some("enabled")
        {
            thinking.shift_remove("budget_tokens");
        }
    } else {
        extra.entry("enable_thinking").or_insert(json!(true));
        extra.entry("preserve_thinking").or_insert(json!(true));
        if let Some(enabled) = request.thinking {
            extra.insert("enable_thinking".into(), json!(enabled));
        }
    }
    for (key, value) in extra {
        body.entry(key).or_insert(value);
    }
    beta
}

pub(super) fn cache_parts_bytes(parts: &[CachePart]) -> usize {
    parts.iter().fold(0usize, |size, part| {
        let source = part.source.as_ref().map_or(0, |source| {
            source.path.len() + source.mtime.as_ref().map_or(0, String::len)
        });
        size.saturating_add(
            std::mem::size_of::<CachePart>() + part.label.len() + part.sha.len() + source,
        )
    })
}

/// Conservatively reserves owned copies, JSON slots, escaping, and media expansion before allocation.
pub(super) fn projection_bytes(
    request: &ModelRequest,
    config: &ProviderConfig,
    policy: super::media::ImagePolicy,
) -> Result<usize> {
    fn text(value: &str) -> usize {
        let escapes = value
            .bytes()
            .filter(|byte| matches!(byte, 0..=31 | b'"' | b'\\'))
            .count();
        value.len().saturating_mul(4).saturating_add(escapes * 8)
    }

    fn value(data: &Value, depth: usize) -> Option<usize> {
        if depth > 96 {
            return None;
        }
        let bytes = match data {
            Value::Object(map) => fields(map, depth)?,
            Value::Array(items) => items.iter().try_fold(0usize, |total, item| {
                Some(total.saturating_add(value(item, depth + 1)?))
            })?,
            Value::String(string) => text(string),
            _ => 0,
        };
        Some(192usize.saturating_add(bytes))
    }

    fn fields(data: &Document, depth: usize) -> Option<usize> {
        data.iter().try_fold(0usize, |total, (key, item)| {
            Some(
                total
                    .saturating_add(text(key))
                    .saturating_add(value(item, depth + 1)?),
            )
        })
    }

    fn footprint(
        request: &ModelRequest,
        config: &ProviderConfig,
        image_bytes: u64,
    ) -> Option<usize> {
        let mut work = 8192 + text(&request.model.model_name);
        for label in [
            request.session_id.as_deref(),
            request.reasoning_effort.as_deref(),
        ]
        .into_iter()
        .flatten()
        {
            work = work.saturating_add(text(label));
        }
        let mut encoded = 0u64;
        for message in request.snapshot.messages.iter().chain(request.tail.iter()) {
            work = work.saturating_add(1024 + text(message.uuid.as_deref().unwrap_or_default()));
            work = work.saturating_add(match &message.content {
                ModelContent::System(string) => text(string).saturating_mul(2),
                ModelContent::User {
                    text: string,
                    origin_session_id,
                    ..
                } => text(string) + text(origin_session_id.as_deref().unwrap_or_default()),
                ModelContent::Tool {
                    text: string,
                    tool_call_id,
                    ..
                } => text(string) + text(tool_call_id),
                ModelContent::Assistant(blocks) => {
                    blocks.iter().try_fold(0usize, |used, block| {
                        let block = match block {
                            ContentBlock::Text(string) => text(string),
                            ContentBlock::Thinking {
                                text: string,
                                signature,
                                ..
                            } => text(string) + text(signature.as_deref().unwrap_or_default()),
                            ContentBlock::ToolUse(call) => {
                                text(&call.id) + text(&call.name) + 2 * fields(&call.arguments, 0)?
                            }
                        };
                        Some(used.saturating_add(block).saturating_add(768))
                    })?
                }
            });
            for media in super::media::attachments(&message.content).0 {
                encoded = encoded.saturating_add((media.bytes.max(0) as u64).div_ceil(3) * 4);
                work = work.saturating_add(1024 + text(&media.mime) + text(&media.id));
            }
        }
        for tool in request.snapshot.tools.iter() {
            work = work
                .saturating_add(2048 + text(tool.effective_llm_name()) + text(&tool.description));
            for param in &tool.params {
                work = work.saturating_add(512 + fields(param, 0)?);
            }
        }
        for part in request.snapshot.cache_parts.iter() {
            work = work.saturating_add(256 + text(&part.label) + text(&part.sha));
            if let Some(source) = &part.source {
                work = work.saturating_add(
                    text(&source.path) + text(source.mtime.as_deref().unwrap_or_default()),
                );
            }
        }
        let extras = config
            .options
            .get("extra_body")
            .map_or(Some(0), |extra| value(extra, 0))?;
        Some(
            work.saturating_add(extras)
                .saturating_add(encoded.min(image_bytes) as usize * 5),
        )
    }

    footprint(request, config, policy.bytes).ok_or_else(|| {
        GatewayError::new(
            ErrorKind::InvalidInput,
            "model request exceeds the provider structure limit",
        )
    })
}

pub(super) fn build(
    request: ModelRequest,
    config: &ProviderConfig,
    slots: Vec<Vec<MediaSlot>>,
    cap: usize,
) -> Result<Payload> {
    let anthropic = config.protocol == ProviderProtocol::Anthropic;
    let explicit = config
        .options
        .get("explicit_cache_mode")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let followup = config
        .options
        .get("image_delivery")
        .and_then(Value::as_str)
        .map_or(!anthropic, |value| value == "followup");
    let mut wire = Vec::new();
    let mut system = Vec::new();
    let mut pending = Vec::new();
    let mut history = Vec::new();
    let mut encodings = HashMap::new();

    for (item, slots) in request
        .snapshot
        .messages
        .iter()
        .chain(request.tail.iter())
        .zip(slots)
    {
        if anthropic && let ModelContent::System(text) = &item.content {
            if !text.is_empty() {
                system.push(text.as_str());
            }
            continue;
        }
        let tool = matches!(item.content, ModelContent::Tool { .. });
        if !tool {
            flush_images(&mut wire, &mut pending, anthropic);
        }
        let mut extra = Vec::new();
        for slot in slots {
            match slot {
                MediaSlot::Placeholder(text) => extra.push(text_block(text)),
                MediaSlot::Image { mime, bytes } => {
                    let key = (bytes.as_ptr() as usize, bytes.len());
                    let encoded = encodings
                        .entry(key)
                        .or_insert_with(|| (STANDARD.encode(&bytes), bytes));
                    let block = image_block(anthropic, &mime, &encoded.0);
                    if tool && followup {
                        pending.push(block);
                    } else {
                        extra.push(block);
                    }
                }
            }
        }
        let (role, message) = message(&item.content, extra, anthropic);
        if anthropic && message["content"].as_array().is_some_and(Vec::is_empty) {
            continue;
        }
        if request.cache_probe && role != "system" {
            let id = item
                .uuid
                .as_deref()
                .filter(|id| !id.is_empty())
                .unwrap_or("-");
            history.push(part(format!("history:{id}:{role}"), &message));
        }
        append_message(&mut wire, message, anthropic);
    }
    flush_images(&mut wire, &mut pending, anthropic);
    if explicit {
        mark_last(&mut wire);
    }

    let mut body = Document::new();
    body.insert("model".into(), json!(request.model.model_name));
    body.insert("messages".into(), Value::Array(wire));
    if anthropic {
        body.insert(
            "max_tokens".into(),
            config
                .options
                .get("max_tokens")
                .cloned()
                .unwrap_or(json!(128_000)),
        );
    }
    body.insert("stream".into(), json!(request.stream));
    if !system.is_empty() {
        let text = system.join("\n\n");
        body.insert(
            "system".into(),
            if explicit {
                json!([{"type":"text", "text":text, "cache_control":{"type":"ephemeral"}}])
            } else {
                json!(text)
            },
        );
    }
    let mut tool_parts = Vec::new();
    if !request.snapshot.tools.is_empty() {
        let mut tools = Vec::with_capacity(request.snapshot.tools.len());
        for tool in request.snapshot.tools.iter() {
            let definition = tool_definition(tool, anthropic)?;
            if request.cache_probe {
                tool_parts.push(part(
                    format!("tools:{}", tool.effective_llm_name()),
                    &definition,
                ));
            }
            tools.push(definition);
        }
        body.insert("tools".into(), Value::Array(tools));
    }
    if !anthropic && request.stream {
        body.insert("stream_options".into(), json!({"include_usage":true}));
    }
    let thinking_beta = apply_options(&mut body, &request, config, anthropic);
    if !anthropic {
        if let Some(effort) = request
            .reasoning_effort
            .as_deref()
            .or_else(|| {
                config
                    .options
                    .get("reasoning_effort")
                    .and_then(Value::as_str)
            })
            .filter(|effort| !effort.is_empty())
        {
            body.insert("reasoning_effort".into(), json!(effort));
        }
        if explicit
            && let Some(session) = request
                .session_id
                .as_deref()
                .filter(|session| !session.is_empty())
        {
            body.insert("prompt_cache_key".into(), json!(session));
        }
    }
    let mut parts = Vec::new();
    if request.cache_probe {
        parts.extend_from_slice(&request.snapshot.cache_parts);
        let system = if anthropic {
            body.get("system").cloned().unwrap_or(Value::Null)
        } else {
            Value::Array(
                body["messages"]
                    .as_array()
                    .expect("messages array")
                    .iter()
                    .filter(|item| item["role"] == "system")
                    .cloned()
                    .collect(),
            )
        };
        parts.push(part("system:wire".into(), &system));
        parts.extend(tool_parts);
        parts.extend(history);
    }
    let message_count = request.snapshot.messages.len() + usize::from(request.tail.is_some());
    let body = encode_body(&body, cap.min(MAX_REQUEST_BYTES))?;
    Ok(Payload {
        body,
        parts,
        thinking_beta,
        message_count,
    })
}

fn encode_body(body: &Document, cap: usize) -> Result<bytes::Bytes> {
    struct Writer {
        bytes: Vec<u8>,
        cap: usize,
    }

    impl io::Write for Writer {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            if bytes.len() > self.cap - self.bytes.len() {
                return Err(io::Error::new(
                    io::ErrorKind::FileTooLarge,
                    "provider request body limit",
                ));
            }
            let needed = self.bytes.len() + bytes.len();
            if needed > self.bytes.capacity() {
                let target = needed
                    .max(self.bytes.capacity().saturating_mul(2))
                    .min(self.cap);
                self.bytes.reserve_exact(target - self.bytes.len());
            }
            self.bytes.extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    let mut writer = Writer {
        bytes: Vec::new(),
        cap,
    };
    serde_json::to_writer(&mut writer, body).map_err(|error| {
        let detail = if error.io_error_kind() == Some(io::ErrorKind::FileTooLarge) {
            "model request exceeds the provider body limit"
        } else {
            "could not encode model request"
        };
        GatewayError::new(ErrorKind::InvalidInput, detail)
    })?;
    Ok(writer.bytes.into_boxed_slice().into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn provider_request_encoder_enforces_wire_cap() {
        let body = Document::from_iter([(
            "text".into(),
            json!(
                "α
"
            ),
        )]);
        let size = serde_json::to_vec(&body).unwrap().len();
        assert_eq!(encode_body(&body, size).unwrap().len(), size);
        let error = encode_body(&body, size - 1).unwrap_err();
        assert_eq!(error.kind, ErrorKind::InvalidInput);
        assert!(error.detail.contains("body limit"));
    }
}
