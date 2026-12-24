use std::{
    collections::{BTreeMap, BTreeSet},
    io,
    sync::{Arc, Mutex, OnceLock},
    time::Instant,
};

use indexmap::IndexMap;
use serde::de::Error as _;
use serde_json::{Value, value::RawValue};

use super::{
    budget::{JSON_STRUCTURE_LIMIT, ResponseBudget, json_nodes},
    token_count::TokenCount,
};

use crate::boundary::{
    Document, Result,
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
    pub(super) budget: Option<Arc<ResponseBudget>>,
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

const MAX_TOOL_BYTES: usize = 1 << 20;
const TOOL_NUMBER_RANGE: &str = "Tool call contains an integer outside the supported 64-bit range";

#[derive(Clone, Default)]
pub(super) struct Pending {
    id: String,
    name: String,
    args: Arc<String>,
    emitted: usize,
    initial: Option<Arc<Document>>,
    initial_bytes: usize,
    error: Option<&'static str>,
    initial_error: Option<&'static str>,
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
            initial_bytes: raw.map_or(0, |value| value.get().len()),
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

    fn finish(self, budget: &ResponseBudget) -> Result<ContentBlock> {
        let (arguments, arguments_error) = if let Some(error) = self.error {
            (Document::new(), Some(error.into()))
        } else if self.args.trim().is_empty() {
            (
                self.initial.map(Arc::unwrap_or_clone).unwrap_or_default(),
                self.initial_error.map(str::to_owned),
            )
        } else {
            parse_tool_arguments(&self.args, budget)?
        };
        Ok(ContentBlock::ToolUse(ToolCall {
            id: self.id,
            name: self.name,
            arguments,
            arguments_error,
        }))
    }
}

pub(super) struct ToolFinal(u64, Pending);

pub(super) struct FinalTool {
    index: u64,
    block: Option<ContentBlock>,
    pub(super) extra_bytes: usize,
}

impl FinalTool {
    pub(super) fn rejected_id(&self) -> Option<&str> {
        match &self.block {
            Some(ContentBlock::ToolUse(tool)) if tool.arguments_error.is_some() => Some(&tool.id),
            _ => None,
        }
    }
}

impl ToolFinal {
    pub(super) fn parse(self, budget: &ResponseBudget) -> Result<FinalTool> {
        if self.1.id.is_empty() {
            tracing::warn!("upstream returned a tool call without a pairing ID");
            return Ok(FinalTool {
                index: self.0,
                block: None,
                extra_bytes: 0,
            });
        }
        let raw_bytes = if self.1.args.trim().is_empty() {
            self.1.initial_bytes
        } else {
            self.1.args.len()
        };
        let block = self.1.finish(budget)?;
        let bytes = tool_arg_size(&block);
        Ok(FinalTool {
            index: self.0,
            block: Some(block),
            extra_bytes: bytes.saturating_sub(raw_bytes),
        })
    }
}

fn tool_arg_size(block: &ContentBlock) -> usize {
    let ContentBlock::ToolUse(call) = block else {
        return 0;
    };
    struct Count(usize);
    impl io::Write for Count {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.0 += bytes.len();
            Ok(bytes.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    let mut count = Count(0);
    serde_json::to_writer(&mut count, &call.arguments)
        .expect("infallible tool argument byte count");
    count.0 + call.arguments_error.as_ref().map_or(0, String::len)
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
    } else if input.len() > MAX_TOOL_BYTES {
        Some("Tool call arguments exceed the provider byte limit")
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
    // Raw maps retain last-key selection when a protocol field needs its own decoder.
    let fields: RawObject<'_> = serde_json::from_str(raw)?;
    fields
        .into_iter()
        .map(|(key, value)| {
            let parsed = match key.as_str() {
                "usage" if value.get().starts_with('{') => Ok(Value::Object(Document::new())),
                "message" if anthropic && streaming && value.get().starts_with('{') => {
                    let message: RawObject<'_> = serde_json::from_str(value.get())?;
                    message
                        .into_iter()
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

fn parse_tool_arguments(raw: &str, budget: &ResponseBudget) -> Result<(Document, Option<String>)> {
    let Some(nodes) = json_nodes(raw) else {
        return Ok((Document::new(), Some(JSON_STRUCTURE_LIMIT.into())));
    };
    budget.charge_nodes(nodes)?;
    if raw.trim_start().starts_with('{') && oversized_integer(raw) {
        return Ok((Document::new(), Some(TOOL_NUMBER_RANGE.into())));
    }
    Ok(match serde_json::from_str::<Value>(raw) {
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
    })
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

fn identity_fits(id: &Value, function: &Value) -> bool {
    str_field(id, "id").len() <= 4096 && str_field(function, "name").len() <= 4096
}

fn pending_delta_bytes(call: &Pending) -> usize {
    call.id.len() + call.name.len() + call.args.len() - call.emitted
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

    pub(super) fn install_finals(&mut self, finals: Vec<FinalTool>, anthropic: bool) {
        for FinalTool { index, block, .. } in finals {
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

    fn block_count(&self) -> usize {
        self.pending.len()
            + self.openai_tools.len()
            + self.anthropic_blocks.len()
            + usize::from(!self.text.is_empty())
            + usize::from(!self.reasoning.is_empty())
    }

    pub(super) fn checked_sync(&self, cap: usize) -> bool {
        if self.block_count() > 4096 {
            return false;
        }
        let mut bytes = self.text.len() + self.reasoning.len();
        for block in self
            .openai_tools
            .iter()
            .chain(self.anthropic_blocks.values())
        {
            bytes = bytes.saturating_add(match block {
                ContentBlock::Text(text) => text.len(),
                ContentBlock::Thinking {
                    text, signature, ..
                } => text.len() + signature.as_ref().map_or(0, String::len),
                ContentBlock::ToolUse(tool) => {
                    if tool.id.len() > 4096 || tool.name.len() > 4096 {
                        return false;
                    }
                    tool.id.len() + tool.name.len() + tool_arg_size(block)
                }
            });
            if bytes > cap {
                return false;
            }
        }
        bytes <= cap
    }

    pub(super) fn estimate_delta(
        &self,
        anthropic: bool,
        kind: &str,
        data: &Value,
    ) -> Option<(usize, usize)> {
        let mut blocks = self.block_count();
        let (frames, carried) = if anthropic {
            let index = data["index"].as_u64().unwrap_or_default();
            let block = &data["content_block"];
            let starts = kind == "content_block_start"
                && matches!(
                    block["type"].as_str(),
                    Some("text" | "thinking" | "redacted_thinking" | "tool_use")
                );
            if starts
                && !self.pending.contains_key(&index)
                && !self.anthropic_blocks.contains_key(&index)
            {
                blocks += 1;
            }
            if starts && !identity_fits(block, block) {
                return None;
            }
            let carry = self.pending.get(&index).map_or(0, pending_delta_bytes);
            (
                usize::from(starts || matches!(kind, "content_block_delta" | "content_block_stop")),
                carry,
            )
        } else {
            let choice = &data["choices"][0];
            let delta = &choice["delta"];
            let text = !str_field(delta, "content").is_empty();
            let thinking = !str_field(delta, "reasoning_content").is_empty();
            blocks += usize::from(text && self.text.is_empty())
                + usize::from(thinking && self.reasoning.is_empty());
            let tools = array(&delta["tool_calls"]);
            if tools
                .iter()
                .any(|tool| !identity_fits(tool, &tool["function"]))
            {
                return None;
            }
            let indexes: BTreeSet<_> = tools
                .iter()
                .map(|tool| tool["index"].as_u64().unwrap_or_default())
                .filter(|index| !self.pending.contains_key(index))
                .collect();
            blocks += indexes.len();
            let tool_frames = !tools.is_empty() || choice["finish_reason"] == "tool_calls";
            let count = if tool_frames {
                self.pending.len() + indexes.len()
            } else {
                0
            };
            let carry = if tool_frames {
                self.pending.values().map(pending_delta_bytes).sum()
            } else {
                0
            };
            (usize::from(text) + usize::from(thinking) + count, carry)
        };
        (blocks <= 4096).then_some((frames, carried))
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

    pub(super) fn record_usage(&mut self, patch: UsagePatch, anthropic: bool) -> Result<()> {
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
                    .add(&self.cache_creation, &self.usage.token_count(2))
                    .ok_or_else(|| {
                        crate::boundary::GatewayError::new(
                            crate::boundary::ErrorKind::Overloaded,
                            "upstream token total exceeds the precision limit",
                        )
                    })?,
            )
        } else {
            prompt
        };
        if let Some(count) = prompt {
            self.usage.set_token_count(0, count);
        }
        Ok(())
    }

    pub(super) fn sync(
        &mut self,
        data: &Value,
        raw: &str,
        anthropic: bool,
        budget: &ResponseBudget,
    ) -> Result<()> {
        if anthropic {
            self.usage.stop_reason = data["stop_reason"].as_str().map(str::to_owned);
            let inputs = anthropic_inputs(raw);
            for (index, block) in array(&data["content"]).iter().enumerate() {
                if let Some(block) = anthropic_block(block) {
                    self.anthropic_blocks.insert(index as u64, block);
                } else if block["type"] == "tool_use" {
                    self.tool_attempted = true;
                    let raw_input = inputs.get(index).and_then(|raw| block_input(raw));
                    self.anthropic_blocks.insert(
                        index as u64,
                        Pending::with_input(block, raw_input).finish(budget)?,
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
                let mut pending = Pending {
                    id: str_field(tool, "id").into(),
                    name: str_field(function, "name").into(),
                    ..Pending::default()
                };
                pending.append(&function["arguments"]);
                self.openai_tools.push(pending.finish(budget)?);
            }
            self.usage.stop_reason = choice["finish_reason"].as_str().map(str::to_owned);
        }
        Ok(())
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
