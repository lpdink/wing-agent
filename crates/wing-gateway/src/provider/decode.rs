use std::{collections::BTreeMap, sync::Mutex, time::Instant};

use indexmap::IndexMap;
use serde_json::Value;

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
    reasoning: String,
    text: String,
    openai_tools: Vec<ContentBlock>,
    anthropic_blocks: BTreeMap<u64, ContentBlock>,
    pending: IndexMap<u64, Pending>,
    pub(super) tool_attempted: bool,
    pub(super) usage: Usage,
    pub(super) first: Option<Instant>,
    anthropic_input: u64,
    cache_creation: u64,
}

#[derive(Default)]
struct Pending {
    id: String,
    name: String,
    args: String,
    emitted: usize,
    initial: Option<Document>,
}

impl Pending {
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

    fn finish(self) -> Option<ContentBlock> {
        if self.id.is_empty() {
            tracing::warn!("upstream returned a tool call without a pairing ID");
            return None;
        }
        let (arguments, arguments_error) = if self.args.trim().is_empty() {
            (self.initial.unwrap_or_default(), None)
        } else {
            parse_tool_arguments(&self.args)
        };
        Some(ContentBlock::ToolUse(ToolCall {
            id: self.id,
            name: self.name,
            arguments,
            arguments_error,
        }))
    }
}

fn parse_tool_arguments(raw: &str) -> (Document, Option<String>) {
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

impl ModelProgress for Progress {
    fn snapshot(&self) -> StreamSnapshot {
        let state = self.0.lock().expect("model progress lock");
        let mut pending: Vec<_> = state.pending.iter().collect();
        pending.sort_unstable_by_key(|(index, _)| *index);
        StreamSnapshot {
            attempt: state.number,
            blocks: state.blocks(),
            pending_tools: pending
                .into_iter()
                .filter(|(_, call)| !call.id.is_empty())
                .map(|(_, call)| ToolDelta {
                    id: call.id.clone(),
                    name: call.name.clone(),
                    args_fragment: call.args.clone(),
                    is_final: false,
                })
                .collect(),
            unfinished_tool_calls: state.pending.len(),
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
        self.usage.prompt_tokens = usage["prompt_tokens"].as_u64().unwrap_or_default();
        self.usage.completion_tokens = usage["completion_tokens"].as_u64().unwrap_or_default();
        self.usage.cached_tokens = usage["prompt_tokens_details"]["cached_tokens"]
            .as_u64()
            .unwrap_or_default();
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

    pub(super) fn sync(&mut self, data: &Value, anthropic: bool) {
        if anthropic {
            self.anthropic_usage(&data["usage"]);
            self.usage.stop_reason = data["stop_reason"].as_str().map(str::to_owned);
            for (index, block) in array(&data["content"]).iter().enumerate() {
                if let Some(block) = anthropic_block(block) {
                    self.anthropic_blocks.insert(index as u64, block);
                } else if block["type"] == "tool_use" {
                    self.tool_attempted = true;
                    let (arguments, error) = if block["input"].is_null() {
                        (Document::new(), None)
                    } else if let Some(input) = block["input"].as_object() {
                        (input.clone(), None)
                    } else {
                        (
                            Document::new(),
                            Some("Tool call arguments must be a JSON object".into()),
                        )
                    };
                    self.anthropic_blocks.insert(
                        index as u64,
                        ContentBlock::ToolUse(ToolCall {
                            id: str_field(block, "id").into(),
                            name: str_field(block, "name").into(),
                            arguments,
                            arguments_error: error,
                        }),
                    );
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
                let raw = str_field(function, "arguments");
                let (arguments, arguments_error) = if raw.trim().is_empty() {
                    (Document::new(), None)
                } else {
                    parse_tool_arguments(raw)
                };
                self.openai_tools.push(ContentBlock::ToolUse(ToolCall {
                    id: str_field(tool, "id").into(),
                    name: str_field(function, "name").into(),
                    arguments,
                    arguments_error,
                }));
            }
            self.openai_usage(&data["usage"]);
            self.usage.stop_reason = choice["finish_reason"].as_str().map(str::to_owned);
        }
    }

    pub(super) fn openai(&mut self, data: &Value, frames: &mut Vec<ModelFrame>) {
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
            call.args.push_str(str_field(function, "arguments"));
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
        if finish_tools {
            self.openai_tools
                .extend(self.pending.drain(..).filter_map(|(_, call)| call.finish()));
        }
        if data["usage"].is_object() {
            self.openai_usage(&data["usage"]);
        }
    }

    pub(super) fn anthropic(&mut self, kind: &str, data: &Value, frames: &mut Vec<ModelFrame>) {
        let index = data["index"].as_u64().unwrap_or_default();
        match kind {
            "message_start" => self.anthropic_usage(&data["message"]["usage"]),
            "message_delta" => {
                self.anthropic_usage(&data["usage"]);
                if let Some(reason) = nonempty(str_field(&data["delta"], "stop_reason")) {
                    self.usage.stop_reason = Some(reason.into());
                }
            }
            "content_block_start" => self.anthropic_start(index, &data["content_block"], frames),
            "content_block_delta" => self.anthropic_delta(index, &data["delta"], frames),
            "content_block_stop" => {
                if let Some(mut call) = self.pending.shift_remove(&index) {
                    frames.extend(call.delta(true));
                    if let Some(block) = call.finish() {
                        self.anthropic_blocks.insert(index, block);
                    }
                }
            }
            _ => (),
        }
    }

    fn anthropic_start(&mut self, index: u64, data: &Value, frames: &mut Vec<ModelFrame>) {
        match str_field(data, "type") {
            "tool_use" => {
                self.tool_attempted = true;
                self.anthropic_blocks.remove(&index);
                self.pending.insert(
                    index,
                    Pending {
                        id: str_field(data, "id").into(),
                        name: str_field(data, "name").into(),
                        initial: data["input"].as_object().cloned(),
                        ..Pending::default()
                    },
                );
                self.first.get_or_insert_with(Instant::now);
            }
            "server_tool_use" => self.tool_attempted = true,
            _ => {
                if let Some(block) = anthropic_block(data) {
                    self.pending.shift_remove(&index);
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
                    call.args.push_str(str_field(data, "partial_json"));
                    frames.extend(call.delta(false));
                }
            }
            _ => (),
        }
    }
}
