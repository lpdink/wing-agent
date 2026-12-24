use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex, OnceLock},
    time::Instant,
};

use indexmap::IndexMap;
use serde::de::Error as _;
use serde_json::{Value, value::RawValue};

use super::token_count::{MAX_DIGITS, TokenCount};

use crate::boundary::{
    Document,
    model::{CachePart, ContentBlock, ToolCall},
    provider::{ModelFrame, ModelProgress, StreamSnapshot, ToolDelta, Usage},
};

#[derive(Default)]
pub(super) struct Progress(
    pub(super) Mutex<Attempt>,
    pub(super) OnceLock<Arc<[CachePart]>>,
);

#[derive(Default)]
pub(super) struct Attempt {
    pub(super) number: Option<u32>,
    pub(super) discarded: bool,
    sealed: Option<Arc<Attempt>>,
    reasoning: String,
    text: String,
    openai_tools: Vec<ContentBlock>,
    anthropic_blocks: BTreeMap<u64, ContentBlock>,
    pending: IndexMap<u64, Pending>,
    pub(super) tool_attempted: bool,
    pub(super) prior_tool_attempted: bool,
    pub(super) usage: Usage,
    pub(super) first: Option<Instant>,
    pub(super) usage_at: Option<Instant>,
    pub(super) reported_usage: bool,
    anthropic_input: TokenCount,
    cache_creation: TokenCount,
}

const TOOL_NUMBER_RANGE: &str = "Tool call contains an integer outside the supported 64-bit range";

#[derive(Clone, Default)]
pub(super) struct Pending {
    id: Arc<str>,
    name: Arc<str>,
    args: Arc<String>,
    emitted: usize,
    initial: Option<Arc<Document>>,
    error: Option<&'static str>,
    initial_error: Option<&'static str>,
}

impl Pending {
    fn append(&mut self, value: &Value) {
        match value {
            Value::Null => (),
            Value::String(text) => Arc::make_mut(&mut self.args).push_str(text),
            _ => {
                self.error
                    .get_or_insert("Tool call arguments fragment must be a JSON string");
            }
        }
    }

    fn with_input(data: &Value, raw: Option<&RawValue>) -> Self {
        let value = &data["input"];
        let error = match raw {
            Some(raw) => input_error(raw),
            None if !value.is_null() => {
                Some("Tool call arguments could not be verified from the original input")
            }
            None => None,
        };
        Self {
            id: str_field(data, "id").into(),
            name: str_field(data, "name").into(),
            initial: if error.is_none() {
                value.as_object().cloned().map(Arc::new)
            } else {
                None
            },
            error: error.filter(|error| *error != TOOL_UTF8),
            initial_error: error.filter(|error| *error == TOOL_UTF8),
            ..Self::default()
        }
    }

    fn delta(&mut self, is_final: bool) -> Option<ModelFrame> {
        let fragment = &self.args[self.emitted..];
        if self.id.is_empty() || (fragment.is_empty() && !is_final) {
            return None;
        }
        self.emitted = self.args.len();
        Some(ModelFrame::ToolDelta(ToolDelta {
            id: self.id.to_string(),
            name: self.name.to_string(),
            args_fragment: fragment.into(),
            is_final,
        }))
    }

    fn finish(self) -> ContentBlock {
        let (arguments, arguments_error) = if let Some(error) = self.error {
            (Document::new(), Some(error.into()))
        } else if self.args.trim().is_empty() {
            (
                self.initial.map(Arc::unwrap_or_clone).unwrap_or_default(),
                self.initial_error.map(str::to_owned),
            )
        } else {
            parse_tool_arguments(&self.args)
        };
        ContentBlock::ToolUse(ToolCall {
            id: self.id.to_string(),
            name: self.name.to_string(),
            arguments,
            arguments_error,
        })
    }
}

pub(super) enum ToolFinalization {
    OpenAi(IndexMap<u64, Pending>),
    Anthropic(u64, Pending),
}

pub(super) struct FinalizedTools {
    frames: Vec<ModelFrame>,
    blocks: Vec<(u64, Option<ContentBlock>)>,
}

impl ToolFinalization {
    pub(super) fn parse(self, data: &Value) -> FinalizedTools {
        let mut frames = Vec::new();
        let mut finish = |index, mut call: Pending| {
            frames.extend(call.delta(true));
            let block = if call.id.is_empty() {
                tracing::warn!("upstream returned a tool call without a pairing ID");
                None
            } else {
                Some(call.finish())
            };
            (index, block)
        };
        let blocks: Vec<_> = match self {
            Self::OpenAi(mut pending) => {
                update_openai_pending(
                    &mut pending,
                    array(&data["choices"][0]["delta"]["tool_calls"]),
                );
                pending
                    .into_iter()
                    .map(|(index, call)| finish(index, call))
                    .collect()
            }
            Self::Anthropic(index, call) => vec![finish(index, call)],
        };
        let rejected: std::collections::HashSet<_> = blocks
            .iter()
            .filter_map(|(_, block)| match block {
                Some(ContentBlock::ToolUse(tool)) if tool.arguments_error.is_some() => {
                    Some(tool.id.as_str())
                }
                _ => None,
            })
            .collect();
        for frame in &mut frames {
            if let ModelFrame::ToolDelta(delta) = frame
                && rejected.contains(delta.id.as_str())
            {
                delta.is_final = false;
            }
        }
        FinalizedTools { frames, blocks }
    }
}

fn update_openai_pending(pending: &mut IndexMap<u64, Pending>, tools: &[Value]) {
    for tool in tools {
        let call = pending
            .entry(tool["index"].as_u64().unwrap_or_default())
            .or_default();
        if let Some(id) = nonempty(str_field(tool, "id")) {
            call.id = id.into();
        }
        let function = &tool["function"];
        if let Some(name) = nonempty(str_field(function, "name")) {
            call.name = name.into();
        }
        call.append(&function["arguments"]);
    }
}

type RawObject<'a> = IndexMap<String, &'a RawValue>;

fn raw_field<'a>(raw: &'a str, field: &str) -> Option<&'a RawValue> {
    serde_json::from_str::<RawObject<'a>>(raw)
        .ok()?
        .get(field)
        .copied()
}

const TOOL_UTF8: &str =
    "Tool call arguments must be valid UTF-8. Replace lone surrogate characters.";

fn input_error(raw: &RawValue) -> Option<&'static str> {
    let input = raw.get().trim_start();
    if input == "null" {
        None
    } else if !input.starts_with('{') {
        Some("Tool call arguments must be a JSON object")
    } else if oversized_integer(input) {
        Some(TOOL_NUMBER_RANGE)
    } else if has_lone_surrogate(input) {
        Some(TOOL_UTF8)
    } else {
        None
    }
}

fn has_lone_surrogate(raw: &str) -> bool {
    fn escaped_unit(bytes: &[u8]) -> Option<u16> {
        let hex = bytes.strip_prefix(b"\\u")?.get(..4)?;
        u16::from_str_radix(std::str::from_utf8(hex).ok()?, 16).ok()
    }
    let mut rest = raw.as_bytes();
    while let Some(offset) = memchr::memchr(b'\\', rest) {
        rest = &rest[offset..];
        let Some(unit) = escaped_unit(rest) else {
            rest = &rest[rest.len().min(2)..];
            continue;
        };
        rest = &rest[6..];
        if (0xD800..=0xDBFF).contains(&unit) {
            if !escaped_unit(rest).is_some_and(|next| (0xDC00..=0xDFFF).contains(&next)) {
                return true;
            }
            rest = &rest[6..];
        } else if (0xDC00..=0xDFFF).contains(&unit) {
            return true;
        }
    }
    false
}

fn block_input(raw: &RawValue) -> Option<&RawValue> {
    raw_field(raw.get(), "input")
}

pub(super) fn anthropic_input(raw: &str, data: &Value) -> Option<Pending> {
    let block = &data["content_block"];
    if block["type"] != "tool_use" {
        return None;
    }
    let input = raw_field(raw, "content_block").and_then(block_input);
    Some(Pending::with_input(block, input))
}

fn anthropic_inputs(raw: &str) -> Vec<&RawValue> {
    raw_field(raw, "content")
        .and_then(|content| serde_json::from_str(content.get()).ok())
        .unwrap_or_default()
}

pub(super) fn parse_response(
    raw: &str,
    anthropic: bool,
    streaming: bool,
) -> serde_json::Result<Value> {
    let result = serde_json::from_str(raw);
    if result.is_ok() {
        return result;
    }
    // Raw values validate skipped metadata without constructing its tree.
    let fields: RawObject<'_> = serde_json::from_str(raw)?;
    if integer_literals(raw).any(|number| number.trim_start_matches('-').len() > MAX_DIGITS) {
        return Err(serde_json::Error::custom(
            "upstream JSON integer exceeds Python's decimal conversion limit",
        ));
    }
    fields
        .into_iter()
        .filter(|(key, _)| response_field(key, anthropic, streaming))
        .map(|(key, value)| {
            let parsed = match key.as_str() {
                "usage" if value.get().starts_with('{') => Ok(Value::Object(Document::new())),
                "message" if anthropic && streaming && value.get().starts_with('{') => {
                    let message: RawObject<'_> = serde_json::from_str(value.get())?;
                    message
                        .into_iter()
                        .filter(|(key, _)| matches!(key.as_str(), "usage" | "content"))
                        .map(|(key, raw)| {
                            let value = if key == "usage" && raw.get().starts_with('{') {
                                Value::Object(Document::new())
                            } else {
                                serde_json::from_str(raw.get())?
                            };
                            Ok((key, value))
                        })
                        .collect::<serde_json::Result<Document>>()
                        .map(Value::Object)
                }
                "content_block" if anthropic && streaming => parse_anthropic_block(value),
                "content" if anthropic && !streaming && value.get().starts_with('[') => {
                    let blocks: Vec<&RawValue> = serde_json::from_str(value.get())?;
                    blocks
                        .into_iter()
                        .map(parse_anthropic_block)
                        .collect::<serde_json::Result<Vec<_>>>()
                        .map(Value::Array)
                }
                _ => serde_json::from_str(value.get()),
            }?;
            Ok((key, parsed))
        })
        .collect::<serde_json::Result<Document>>()
        .map(Value::Object)
}

fn response_field(key: &str, anthropic: bool, streaming: bool) -> bool {
    matches!(key, "usage" | "error" | "type" | "choices")
        || (anthropic
            && if streaming {
                matches!(key, "message" | "index" | "content_block" | "delta")
            } else {
                matches!(key, "content" | "stop_reason")
            })
}

#[derive(Default)]
pub(super) struct UsagePatch {
    prompt: Option<TokenCount>,
    completion: Option<TokenCount>,
    cached: Option<TokenCount>,
    creation: Option<TokenCount>,
}

pub(super) fn usage_patch(
    raw: &str,
    anthropic: bool,
    start: bool,
) -> serde_json::Result<UsagePatch> {
    let raw = if start {
        raw_field(raw, "message").and_then(|message| raw_field(message.get(), "usage"))
    } else {
        raw_field(raw, "usage")
    };
    let Some(raw) = raw.filter(|raw| raw.get().starts_with('{')) else {
        return Ok(UsagePatch::default());
    };
    // Select the final member of duplicate usage keys just as the response map does.
    let fields: RawObject<'_> = serde_json::from_str(raw.get())?;
    let get = |key| fields.get(key).copied().filter(|raw| raw.get() != "null");
    let count = |raw: Option<&RawValue>| {
        raw.filter(|raw| raw.get() != "null")
            .map(|raw| {
                TokenCount::from_provider(raw)
                    .ok_or_else(|| serde_json::Error::custom("invalid upstream token count"))
            })
            .transpose()
    };
    if anthropic {
        Ok(UsagePatch {
            prompt: count(get("input_tokens"))?,
            completion: count(get("output_tokens"))?,
            cached: count(get("cache_read_input_tokens"))?,
            creation: count(get("cache_creation_input_tokens"))?,
        })
    } else {
        Ok(UsagePatch {
            prompt: count(get("prompt_tokens"))?,
            completion: count(get("completion_tokens"))?,
            cached: count(
                get("prompt_tokens_details")
                    .and_then(|details| raw_field(details.get(), "cached_tokens")),
            )?,
            creation: None,
        })
    }
}

impl UsagePatch {
    pub(super) fn openai_sample(&self) -> Usage {
        let mut usage = Usage::default();
        for (index, count) in [&self.prompt, &self.completion, &self.cached]
            .into_iter()
            .enumerate()
        {
            if let Some(count) = count {
                usage.set_token_count(index, count.clone());
            }
        }
        usage
    }

    pub(super) fn has_counts(&self) -> bool {
        self.prompt.is_some()
            || self.completion.is_some()
            || self.cached.is_some()
            || self.creation.is_some()
    }
}

fn parse_anthropic_block(block: &RawValue) -> serde_json::Result<Value> {
    let result = serde_json::from_str(block.get());
    if result.is_ok() {
        return result;
    }
    let fields: RawObject<'_> = serde_json::from_str(block.get())?;
    if !fields.get("type").is_some_and(|kind| {
        serde_json::from_str::<String>(kind.get()).is_ok_and(|kind| kind == "tool_use")
    }) {
        return result;
    }
    fields
        .into_iter()
        .map(|(key, value)| {
            if key == "input" && input_error(value).is_some() {
                return Ok((key, Value::Object(Document::new())));
            }
            Ok((key, serde_json::from_str(value.get())?))
        })
        .collect::<serde_json::Result<Document>>()
        .map(Value::Object)
}

fn integer_literals(raw: &str) -> impl Iterator<Item = &str> {
    let mut quoted = false;
    let mut bytes = raw.bytes().enumerate().peekable();
    std::iter::from_fn(move || {
        while let Some((start, byte)) = bytes.next() {
            match byte {
                b'"' => quoted = !quoted,
                b'\\' if quoted => {
                    bytes.next();
                }
                b'-' | b'0'..=b'9' if !quoted => {
                    let mut end = start + 1;
                    while let Some(&(offset, part)) = bytes.peek() {
                        if !matches!(part, b'0'..=b'9' | b'-' | b'+' | b'.' | b'e' | b'E') {
                            break;
                        }
                        bytes.next();
                        end = offset + 1;
                    }
                    let number = &raw[start..end];
                    if !number.contains(['e', 'E', '.']) {
                        return Some(number);
                    }
                }
                _ => (),
            }
        }
        None
    })
}

fn oversized_integer(raw: &str) -> bool {
    integer_literals(raw).any(|number| {
        number.len() >= 19
            && if number.starts_with('-') {
                number.parse::<i64>().is_err()
            } else {
                number.parse::<u64>().is_err()
            }
    })
}

fn parse_tool_arguments(raw: &str) -> (Document, Option<String>) {
    if raw.trim_start().starts_with('{') && oversized_integer(raw) {
        return (Document::new(), Some(TOOL_NUMBER_RANGE.into()));
    }
    match serde_json::from_str::<Value>(raw) {
        Ok(Value::Object(fields)) => (fields, None),
        Ok(_) => (
            Document::new(),
            Some(format!(
                "Tool call arguments must be a JSON object. Arguments received:\n{raw}"
            )),
        ),
        Err(error) => {
            let description = if error.to_string().contains("surrogate")
                || error.to_string().contains("unicode code point")
            {
                TOOL_UTF8.into()
            } else {
                format!("Invalid JSON in tool call arguments: {error}. Arguments received:\n{raw}")
            };
            (Document::new(), Some(description))
        }
    }
}

impl Progress {
    pub(super) fn seal(&self) -> Arc<Attempt> {
        let mut state = self.0.lock().expect("model progress lock");
        if let Some(sealed) = &state.sealed {
            return sealed.clone();
        }
        let sealed = Arc::new(std::mem::take(&mut *state));
        state.sealed = Some(sealed.clone());
        sealed
    }
}

impl ModelProgress for Progress {
    fn cache_parts(&self) -> Option<Arc<[CachePart]>> {
        self.1.get().cloned()
    }

    fn snapshot(&self) -> StreamSnapshot {
        let state = self.0.lock().expect("model progress lock");
        if let Some(sealed) = state.sealed.clone() {
            drop(state);
            sealed.snapshot()
        } else {
            state.snapshot()
        }
    }

    fn discarded_attempt(&self) -> Option<u32> {
        let state = self.0.lock().expect("model progress lock");
        let attempt = state.sealed.as_deref().unwrap_or(&state);
        attempt
            .number
            .filter(|_| state.discarded || attempt.discarded)
    }
}

fn str_field<'a>(value: &'a Value, key: &str) -> &'a str {
    value[key].as_str().unwrap_or_default()
}

fn array(value: &Value) -> &[Value] {
    value.as_array().map(Vec::as_slice).unwrap_or_default()
}

fn nonempty(str: &str) -> Option<&str> {
    (!str.is_empty()).then_some(str)
}

fn visible(block: &ContentBlock) -> bool {
    match block {
        ContentBlock::Text(text) => !text.is_empty(),
        ContentBlock::Thinking {
            text,
            signature,
            redacted,
        } => {
            *redacted
                || !text.trim().is_empty()
                || signature.as_ref().is_some_and(|s| !s.is_empty())
        }
        ContentBlock::ToolUse(_) => true,
    }
}

fn anthropic_block(value: &Value) -> Option<ContentBlock> {
    match str_field(value, "type") {
        "text" => Some(ContentBlock::Text(str_field(value, "text").into())),
        "thinking" => Some(ContentBlock::Thinking {
            text: str_field(value, "thinking").into(),
            signature: value["signature"].as_str().map(str::to_owned),
            redacted: false,
        }),
        "redacted_thinking" => Some(ContentBlock::Thinking {
            text: String::new(),
            signature: Some(str_field(value, "data").into()),
            redacted: true,
        }),
        _ => None,
    }
}

impl Attempt {
    fn snapshot(&self) -> StreamSnapshot {
        let mut pending: Vec<_> = self.pending.iter().collect();
        pending.sort_unstable_by_key(|(index, _)| *index);
        StreamSnapshot {
            attempt: self.number,
            blocks: self.blocks(),
            unfinished_tool_calls: self.pending.len(),
            pending_tools: pending
                .into_iter()
                .filter(|(_, call)| !call.id.is_empty())
                .map(|(_, call)| ToolDelta {
                    id: call.id.to_string(),
                    name: call.name.to_string(),
                    args_fragment: call.args.as_str().into(),
                    is_final: false,
                })
                .collect(),
        }
    }

    pub(super) fn stage_finals(
        &self,
        anthropic: bool,
        kind: &str,
        data: &Value,
    ) -> Option<ToolFinalization> {
        if anthropic {
            if kind == "content_block_stop" {
                let index = data["index"].as_u64().unwrap_or_default();
                return self
                    .pending
                    .get(&index)
                    .map(|call| ToolFinalization::Anthropic(index, call.clone()));
            }
        } else if data["choices"][0]["finish_reason"] == "tool_calls" {
            return Some(ToolFinalization::OpenAi(self.pending.clone()));
        }
        None
    }

    fn install_finals(
        &mut self,
        finals: FinalizedTools,
        anthropic: bool,
        frames: &mut Vec<ModelFrame>,
    ) {
        frames.extend(finals.frames);
        for (index, block) in finals.blocks {
            self.pending.swap_remove(&index);
            if let Some(block) = block {
                if anthropic {
                    self.anthropic_blocks.insert(index, block);
                } else {
                    self.openai_tools.push(block);
                }
            }
        }
    }

    pub(super) fn blocks(&self) -> Vec<ContentBlock> {
        let mut blocks = Vec::new();
        if !self.reasoning.is_empty() {
            blocks.push(ContentBlock::Thinking {
                text: self.reasoning.clone(),
                signature: None,
                redacted: false,
            });
        }
        if !self.text.is_empty() {
            blocks.push(ContentBlock::Text(self.text.clone()));
        }
        blocks.extend(self.openai_tools.iter().cloned());
        blocks.extend(
            self.anthropic_blocks
                .values()
                .filter(|block| visible(block))
                .cloned(),
        );
        blocks
    }

    pub(super) fn record_usage(&mut self, patch: UsagePatch, anthropic: bool) {
        let UsagePatch {
            prompt,
            completion,
            cached,
            creation,
        } = patch;
        if let Some(count) = completion {
            self.usage.set_token_count(1, count);
        }
        if let Some(count) = cached {
            self.usage.set_token_count(2, count);
        }
        let prompt = if anthropic {
            if let Some(count) = prompt {
                self.anthropic_input = count;
            }
            if let Some(count) = creation {
                self.cache_creation = count;
            }
            Some(
                self.anthropic_input
                    .add(&self.cache_creation, &self.usage.token_count(2)),
            )
        } else {
            prompt
        };
        if let Some(count) = prompt {
            self.usage.set_token_count(0, count);
        }
    }

    pub(super) fn sync(&mut self, data: &Value, raw: &str, anthropic: bool) {
        if anthropic {
            self.usage.stop_reason = data["stop_reason"].as_str().map(str::to_owned);
            let inputs = anthropic_inputs(raw);
            for (index, block) in array(&data["content"]).iter().enumerate() {
                if let Some(block) = anthropic_block(block) {
                    self.anthropic_blocks.insert(index as u64, block);
                } else if block["type"] == "tool_use" {
                    self.tool_attempted = true;
                    let raw_input = inputs.get(index).and_then(|raw| block_input(raw));
                    self.anthropic_blocks
                        .insert(index as u64, Pending::with_input(block, raw_input).finish());
                } else if block["type"] == "server_tool_use" {
                    self.tool_attempted = true;
                }
            }
        } else {
            let choice = &data["choices"][0];
            let message = &choice["message"];
            self.text = str_field(message, "content").into();
            self.reasoning = str_field(message, "reasoning_content").into();
            self.tool_attempted = !message["function_call"].is_null();
            for tool in array(&message["tool_calls"]) {
                self.tool_attempted = true;
                let function = &tool["function"];
                let mut pending = Pending {
                    id: str_field(tool, "id").into(),
                    name: str_field(function, "name").into(),
                    ..Pending::default()
                };
                pending.append(&function["arguments"]);
                self.openai_tools.push(pending.finish());
            }
            self.usage.stop_reason = choice["finish_reason"].as_str().map(str::to_owned);
        }
    }

    pub(super) fn openai(
        &mut self,
        data: &Value,
        finals: Option<FinalizedTools>,
        frames: &mut Vec<ModelFrame>,
    ) {
        let choice = &data["choices"][0];
        let delta = &choice["delta"];
        let reason = nonempty(str_field(choice, "finish_reason"));
        if self.usage.stop_reason.is_none() {
            self.usage.stop_reason = reason.map(str::to_owned);
        }
        if let Some(text) = nonempty(str_field(delta, "reasoning_content")) {
            self.reasoning.push_str(text);
            frames.push(ModelFrame::Reasoning(text.into()));
        }
        if let Some(text) = nonempty(str_field(delta, "content")) {
            self.text.push_str(text);
            frames.push(ModelFrame::Text(text.into()));
        }
        let tools = array(&delta["tool_calls"]);
        self.tool_attempted |= !tools.is_empty() || !delta["function_call"].is_null();
        if !frames.is_empty() || !tools.is_empty() {
            self.first.get_or_insert_with(Instant::now);
        }
        if let Some(finals) = finals {
            self.install_finals(finals, false, frames);
        } else if !tools.is_empty() {
            update_openai_pending(&mut self.pending, tools);
            frames.extend(
                self.pending
                    .values_mut()
                    .filter_map(|call| call.delta(false)),
            );
        }
    }

    pub(super) fn anthropic(
        &mut self,
        kind: &str,
        data: &Value,
        block_input: Option<Pending>,
        finals: Option<FinalizedTools>,
        frames: &mut Vec<ModelFrame>,
    ) {
        let index = data["index"].as_u64().unwrap_or_default();
        match kind {
            "message_delta" => {
                if let Some(reason) = nonempty(str_field(&data["delta"], "stop_reason")) {
                    self.usage.stop_reason = Some(reason.into());
                }
            }
            "content_block_start" => {
                self.anthropic_start(index, &data["content_block"], block_input, frames)
            }
            "content_block_delta" => self.anthropic_delta(index, &data["delta"], frames),
            "content_block_stop" => {
                if let Some(finals) = finals {
                    self.install_finals(finals, true, frames);
                }
            }
            _ => (),
        }
    }

    fn anthropic_start(
        &mut self,
        index: u64,
        data: &Value,
        block_input: Option<Pending>,
        frames: &mut Vec<ModelFrame>,
    ) {
        match str_field(data, "type") {
            "tool_use" => {
                self.tool_attempted = true;
                self.anthropic_blocks.remove(&index);
                if let Some(call) = block_input {
                    self.pending.insert(index, call);
                }
                self.first.get_or_insert_with(Instant::now);
            }
            "server_tool_use" => self.tool_attempted = true,
            _ => {
                if let Some(block) = anthropic_block(data) {
                    self.pending.swap_remove(&index);
                    if visible(&block) {
                        self.first.get_or_insert_with(Instant::now);
                        match &block {
                            ContentBlock::Text(text) if !text.is_empty() => {
                                frames.push(ModelFrame::Text(text.clone()))
                            }
                            ContentBlock::Thinking {
                                text,
                                redacted: false,
                                ..
                            } if !text.is_empty() => {
                                frames.push(ModelFrame::Reasoning(text.clone()))
                            }
                            _ => (),
                        }
                    }
                    self.anthropic_blocks.insert(index, block);
                }
            }
        }
    }

    fn anthropic_delta(&mut self, index: u64, data: &Value, frames: &mut Vec<ModelFrame>) {
        let block = self.anthropic_blocks.get_mut(&index);
        match str_field(data, "type") {
            "text_delta" => {
                if let Some(ContentBlock::Text(buffer)) = block
                    && let Some(text) = nonempty(str_field(data, "text"))
                {
                    buffer.push_str(text);
                    frames.push(ModelFrame::Text(text.into()));
                    self.first.get_or_insert_with(Instant::now);
                }
            }
            "thinking_delta" => {
                if let Some(ContentBlock::Thinking {
                    text: buffer,
                    redacted: false,
                    ..
                }) = block
                    && let Some(text) = nonempty(str_field(data, "thinking"))
                {
                    buffer.push_str(text);
                    frames.push(ModelFrame::Reasoning(text.into()));
                    self.first.get_or_insert_with(Instant::now);
                }
            }
            "signature_delta" => {
                if let Some(ContentBlock::Thinking {
                    signature,
                    redacted: false,
                    ..
                }) = block
                    && let Some(text) = nonempty(str_field(data, "signature"))
                {
                    signature.get_or_insert_with(String::new).push_str(text);
                }
            }
            "input_json_delta" => {
                self.tool_attempted = true;
                if let Some(call) = self.pending.get_mut(&index) {
                    call.append(&data["partial_json"]);
                    frames.extend(call.delta(false));
                }
            }
            _ => (),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn finishing_event_publishes_text_and_paired_tool_at_one_snapshot_cut() {
        let progress = Progress::default();
        let initial = json!({"choices":[{"delta":{"content":"before","tool_calls":[{"id":"tool","function":{"name":"Demo","arguments":"{"}}]}}]});
        let final_event = json!({"choices":[{"finish_reason":"tool_calls","delta":{"content":" after","tool_calls":[{"function":{"arguments":format!("\"value\":\"{}\"}}", "x".repeat(1 << 20))}}]}}]});
        let mut frames = Vec::new();
        progress
            .0
            .lock()
            .unwrap()
            .openai(&initial, None, &mut frames);
        let staged = progress
            .0
            .lock()
            .unwrap()
            .stage_finals(false, "", &final_event)
            .unwrap();
        let unpublished = progress.snapshot();
        assert_eq!(unpublished.unfinished_tool_calls, 1);
        assert!(
            matches!(unpublished.blocks.as_slice(), [ContentBlock::Text(text)] if text == "before")
        );
        let finalized = staged.parse(&final_event);
        assert_eq!(progress.snapshot().pending_tools[0].args_fragment, "{");
        frames.clear();
        progress
            .0
            .lock()
            .unwrap()
            .openai(&final_event, Some(finalized), &mut frames);
        let published = progress.snapshot();
        assert_eq!(published.unfinished_tool_calls, 0);
        assert!(
            matches!(published.blocks.as_slice(), [ContentBlock::Text(text), ContentBlock::ToolUse(call)]
            if text == "before after" && call.id == "tool" && call.arguments["value"].as_str().unwrap().len() == 1 << 20)
        );
        assert!(
            matches!(frames.last(), Some(ModelFrame::ToolDelta(delta)) if delta.is_final && delta.id == "tool")
        );
    }
}
