use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
    time::Instant,
};

use indexmap::IndexMap;
use serde::Deserialize;
use serde_json::{Value, value::RawValue};

use super::budget::ResponseBudget;

use crate::boundary::{
    Document,
    model::{ContentBlock, ToolCall},
    provider::{ModelFrame, ModelProgress, StreamSnapshot, ToolDelta, Usage},
};

#[derive(Default)]
pub(super) struct Progress(pub(super) Mutex<Attempt>);

#[derive(Default)]
pub(super) struct Attempt {
    pub(super) number: Option<u32>,
    pub(super) budget: Option<Arc<ResponseBudget>>,
    sealed: Option<Arc<Attempt>>,
    reasoning: String,
    text: String,
    openai_tools: Vec<ContentBlock>,
    anthropic_blocks: BTreeMap<u64, ContentBlock>,
    pending: IndexMap<u64, Pending>,
    pub(super) tool_attempted: bool,
    pub(super) usage: Usage,
    pub(super) first: Option<Instant>,
    pub(super) usage_at: Option<Instant>,
    anthropic_input: u64,
    cache_creation: u64,
}

const MAX_TOOL_BYTES: usize = 1 << 20;
const TOOL_NUMBER_RANGE: &str = "Tool call contains an integer outside the supported 64-bit range";

#[derive(Clone, Default)]
pub(super) struct Pending {
    id: String,
    name: String,
    args: Arc<String>,
    emitted: usize,
    initial: Option<Arc<Document>>,
    error: Option<&'static str>,
}

impl Pending {
    fn append(&mut self, value: &Value) {
        match value {
            Value::Null => (),
            Value::String(text) if text.len() <= MAX_TOOL_BYTES - self.args.len() => {
                Arc::make_mut(&mut self.args).push_str(text);
            }
            Value::String(_) => {
                self.error
                    .get_or_insert("Tool call arguments exceed the provider byte limit");
            }
            _ => {
                self.error
                    .get_or_insert("Tool call arguments fragment must be a JSON string");
            }
        }
    }

    fn with_input(data: &Value, raw: Option<&RawValue>) -> Self {
        let value = &data["input"];
        let error = if value.is_null() {
            None
        } else if !value.is_object() {
            Some("Tool call arguments must be a JSON object")
        } else if raw.is_some_and(|raw| raw.get().len() > MAX_TOOL_BYTES) {
            Some("Tool call arguments exceed the provider byte limit")
        } else {
            raw.and_then(|raw| oversized_integer(raw.get()).then_some(TOOL_NUMBER_RANGE))
        };
        Self {
            id: str_field(data, "id").into(),
            name: str_field(data, "name").into(),
            initial: if error.is_none() {
                value.as_object().cloned().map(Arc::new)
            } else {
                None
            },
            error,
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
            id: self.id.clone(),
            name: self.name.clone(),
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
                None,
            )
        } else {
            parse_tool_arguments(&self.args)
        };
        ContentBlock::ToolUse(ToolCall {
            id: self.id,
            name: self.name,
            arguments,
            arguments_error,
        })
    }
}

pub(super) struct ToolFinal(u64, Pending);

impl ToolFinal {
    pub(super) fn parse(self) -> (u64, Option<ContentBlock>) {
        if self.1.id.is_empty() {
            tracing::warn!("upstream returned a tool call without a pairing ID");
            (self.0, None)
        } else {
            (self.0, Some(self.1.finish()))
        }
    }
}

#[derive(Deserialize)]
struct RawInput<'a> {
    #[serde(borrow)]
    input: Option<&'a RawValue>,
}

#[derive(Deserialize)]
struct RawBlocks<'a> {
    #[serde(borrow)]
    content_block: Option<&'a RawValue>,
    #[serde(borrow)]
    content: Option<Vec<&'a RawValue>>,
}

fn block_input(raw: &RawValue) -> Option<&RawValue> {
    serde_json::from_str::<RawInput<'_>>(raw.get()).ok()?.input
}

pub(super) fn anthropic_input(raw: &str, data: &Value) -> Option<Pending> {
    let block = &data["content_block"];
    if block["type"] != "tool_use" {
        return None;
    }
    let input = serde_json::from_str::<RawBlocks<'_>>(raw)
        .ok()
        .and_then(|blocks| blocks.content_block)
        .and_then(block_input);
    Some(Pending::with_input(block, input))
}

fn anthropic_inputs(raw: &str) -> Vec<&RawValue> {
    serde_json::from_str::<RawBlocks<'_>>(raw)
        .ok()
        .and_then(|message| message.content)
        .unwrap_or_default()
}

pub(super) fn parse_response(raw: &str, anthropic: bool) -> serde_json::Result<Value> {
    let result = serde_json::from_str(raw);
    if result.is_ok() || !anthropic {
        return result;
    }
    let Ok(envelope) = serde_json::from_str::<RawBlocks<'_>>(raw) else {
        return result;
    };
    let mut inputs: Vec<_> = envelope
        .content
        .into_iter()
        .flatten()
        .chain(envelope.content_block)
        .filter_map(block_input)
        .filter(|input| oversized_integer(input.get()))
        .map(|input| {
            let text = input.get();
            let start = text.as_ptr() as usize - raw.as_ptr() as usize;
            start..start + text.len()
        })
        .collect();
    if inputs.is_empty() {
        return result;
    }
    // Leave routing and pairing fields intact when a tool contains a number beyond JSON Value.
    inputs.sort_unstable_by_key(|range| range.start);
    let mut safe = raw.to_owned();
    for range in inputs.into_iter().rev() {
        safe.replace_range(range, "{}");
    }
    serde_json::from_str(&safe)
}

fn oversized_integer(raw: &str) -> bool {
    let mut quoted = false;
    let mut bytes = raw.bytes().enumerate().peekable();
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
                if number.len() >= 19 && !number.contains(['e', 'E', '.']) {
                    let fits = if byte == b'-' {
                        number.parse::<i64>().is_ok()
                    } else {
                        number.parse::<u64>().is_ok()
                    };
                    if !fits {
                        return true;
                    }
                }
            }
            _ => (),
        }
    }
    false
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
                "Tool call arguments must be valid UTF-8. Replace lone surrogate characters.".into()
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
    fn snapshot(&self) -> StreamSnapshot {
        let state = self.0.lock().expect("model progress lock");
        if let Some(sealed) = state.sealed.clone() {
            drop(state);
            sealed.snapshot()
        } else {
            state.snapshot()
        }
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
                    id: call.id.clone(),
                    name: call.name.clone(),
                    args_fragment: call.args.as_str().into(),
                    is_final: false,
                })
                .collect(),
        }
    }

    pub(super) fn install_finals(
        &mut self,
        finals: Vec<(u64, Option<ContentBlock>)>,
        anthropic: bool,
    ) {
        for (index, block) in finals {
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

    pub(super) fn bounded_blocks(&self) -> bool {
        self.pending.len() + self.openai_tools.len() + self.anthropic_blocks.len() <= 4096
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

    fn openai_usage(&mut self, usage: &Value) {
        self.usage.prompt_tokens = usage["prompt_tokens"]
            .as_u64()
            .unwrap_or(self.usage.prompt_tokens);
        self.usage.completion_tokens = usage["completion_tokens"]
            .as_u64()
            .unwrap_or(self.usage.completion_tokens);
        self.usage.cached_tokens = usage["prompt_tokens_details"]["cached_tokens"]
            .as_u64()
            .unwrap_or(self.usage.cached_tokens);
    }

    fn anthropic_usage(&mut self, usage: &Value) {
        self.anthropic_input = usage["input_tokens"]
            .as_u64()
            .unwrap_or(self.anthropic_input);
        self.cache_creation = usage["cache_creation_input_tokens"]
            .as_u64()
            .unwrap_or(self.cache_creation);
        self.usage.completion_tokens = usage["output_tokens"]
            .as_u64()
            .unwrap_or(self.usage.completion_tokens);
        self.usage.cached_tokens = usage["cache_read_input_tokens"]
            .as_u64()
            .unwrap_or(self.usage.cached_tokens);
        self.usage.prompt_tokens = self
            .anthropic_input
            .saturating_add(self.cache_creation)
            .saturating_add(self.usage.cached_tokens);
    }

    pub(super) fn sync(&mut self, data: &Value, raw: &str, anthropic: bool) {
        if anthropic {
            self.anthropic_usage(&data["usage"]);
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
            self.openai_usage(&data["usage"]);
            self.usage.stop_reason = choice["finish_reason"].as_str().map(str::to_owned);
        }
    }

    pub(super) fn openai(&mut self, data: &Value, frames: &mut Vec<ModelFrame>) -> Vec<ToolFinal> {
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
        for tool in tools {
            let call = self
                .pending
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
        let finish_tools = reason == Some("tool_calls");
        if !frames.is_empty() || !tools.is_empty() {
            self.first.get_or_insert_with(Instant::now);
        }
        if !tools.is_empty() || finish_tools {
            frames.extend(
                self.pending
                    .values_mut()
                    .filter_map(|call| call.delta(finish_tools)),
            );
        }
        if data["usage"].is_object() {
            self.openai_usage(&data["usage"]);
        }
        if finish_tools {
            self.pending
                .iter()
                .map(|(&index, call)| ToolFinal(index, call.clone()))
                .collect()
        } else {
            Vec::new()
        }
    }

    pub(super) fn anthropic(
        &mut self,
        kind: &str,
        data: &Value,
        block_input: Option<Pending>,
        frames: &mut Vec<ModelFrame>,
    ) -> Vec<ToolFinal> {
        let index = data["index"].as_u64().unwrap_or_default();
        match kind {
            "message_start" => self.anthropic_usage(&data["message"]["usage"]),
            "message_delta" => {
                self.anthropic_usage(&data["usage"]);
                if let Some(reason) = nonempty(str_field(&data["delta"], "stop_reason")) {
                    self.usage.stop_reason = Some(reason.into());
                }
            }
            "content_block_start" => {
                self.anthropic_start(index, &data["content_block"], block_input, frames)
            }
            "content_block_delta" => self.anthropic_delta(index, &data["delta"], frames),
            "content_block_stop" => {
                if let Some(call) = self.pending.get_mut(&index) {
                    frames.extend(call.delta(true));
                    return vec![ToolFinal(index, call.clone())];
                }
            }
            _ => (),
        }
        Vec::new()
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
