//! `--include-partial-messages`：Anthropic SSE 形状的 `stream_event` 状态机。
//!
//! 置位该旗标时，消费方（Claude Agent SDK / CloudCLI 等）期望在每条消息的
//! 快照帧（`assistant`）之前先收到逐条 `stream_event` 帧
//! （`SDKPartialAssistantMessage`：`event` 是 Anthropic Messages API 的
//! `RawMessageStreamEvent`）。wing 的流式素材是三路 `persist=false` 的瞬态
//! 广播——`text` / `reasoning` / `tool_call_stream`（`tool_call_stream` 的
//! `args_fragment` 是自上次事件以来的**增量**原始参数文本）——本模块把它们
//! 翻译成 SSE 事件序列。
//!
//! **id 一致性（硬要求）**：`message_start` 的 `message.id` 必须与同一消息
//! 最终快照帧的 `message.id` 一致（消费方以它做流式/快照去重）。跨帧关联在
//! 本模块内完成：首个增量铸 id，快照帧（`assistant_turn`）收口时把它交给
//! 渲染器复用。
//!
//! **顺序不变量**（由 ReAct 循环保证）：同一消息的 delta 全部先于它的
//! `assistant_turn`（快照），两者之间不会插入另一条消息的 delta；一轮可含
//! 多条消息，轮边界由 `turn_started` 给出。状态机据此维持「至多一条在途消息、
//! 至多一个打开块」。当前块的增量逐条透传，受未完工具参数阻挡的后续块才暂存，
//! 在当前块完成后按首次出现顺序发出。
//!
//! 帧序（消息收口时）：`…content_block_stop → message_delta → message_stop`，
//! 然后才是快照帧——SDK 的契约就是「最终完整消息仍会作为独立消息到来」。

use std::collections::{HashMap, VecDeque};
use std::io::Write;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::{Value, json};

/// 铸一条消息的 id（`msg_` + 32 位十六进制，与后端 `AssistantTurnEvent.uuid`
/// 的 `uuid4().hex` 同形；真 CLI 的 message id 也是 `msg_` 前缀）。
///
/// 不为此引入 uuid 依赖：单进程内「当前纳秒 + 单调计数器」已保证唯一，且与
/// 本进程其它帧 id（`crate::protocol::generate_request_id`）同一思路。
fn mint_message_id() -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    format!("msg_{nanos:016x}{seq:016x}")
}

const MAX_DEFERRED_BYTES: usize = 1024 * 1024;
const MAX_DEFERRED_EVENTS: usize = 4096;
const MAX_TOOL_IDS: usize = 1024;

/// 在途流式消息（`message_start` 已发、`message_stop` 未发）。
struct OpenMessage {
    id: String,
    open_block: Option<OpenBlock>,
    next_index: usize,
    // 容量或调用 ID 异常后，当前消息退回直接切块。
    deferred: Option<Deferred>,
}

struct OpenBlock {
    index: usize,
    kind: BlockKind,
}

enum BlockKind {
    Prose(Prose),
    Tool {
        id: Option<Arc<str>>,
        boundary: ObjectBoundary,
    },
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Prose {
    Text,
    Thinking,
}

#[derive(Default)]
struct Deferred {
    queue: VecDeque<PendingBlock>,
    // None 表示调用已开始或已结束，当前调用由 open_block 识别。
    tools: HashMap<Arc<str>, Option<QueuedTool>>,
    bytes: usize,
    events: usize,
    prose_run: bool,
}

enum PendingBlock {
    Prose(Prose, Vec<String>),
    Tool(Arc<str>),
}

struct QueuedTool {
    name: String,
    fragments: Vec<String>,
    is_final: bool,
}

enum DegradeReason {
    Budget,
    ReusedToolId,
}

impl Deferred {
    fn fits(&self, bytes: usize, new_id: bool, queued: bool) -> bool {
        bytes <= MAX_DEFERRED_BYTES - self.bytes
            && (!new_id || self.tools.len() < MAX_TOOL_IDS)
            && (!queued || self.events < MAX_DEFERRED_EVENTS)
    }

    fn push_prose(&mut self, kind: Prose, fragment: &str) {
        self.bytes += fragment.len();
        self.events += 1;
        if self.prose_run
            && let Some(PendingBlock::Prose(previous, fragments)) = self.queue.back_mut()
            && *previous == kind
        {
            fragments.push(fragment.to_owned());
        } else {
            self.queue
                .push_back(PendingBlock::Prose(kind, vec![fragment.to_owned()]));
        }
        self.prose_run = true;
    }

    fn release(&mut self, fragments: &[String], name_bytes: usize) {
        self.events -= fragments.len();
        self.bytes -= name_bytes + fragments.iter().map(String::len).sum::<usize>();
    }
}

/// 只识别外层对象边界，JSON 校验与工具参数解释由上游负责。
#[derive(Default)]
enum ObjectBoundary {
    #[default]
    Leading,
    Object {
        depth: usize,
        in_string: bool,
        escaped: bool,
    },
    Complete,
    Unknown,
}

impl ObjectBoundary {
    fn advance(&mut self, fragment: &str) {
        for byte in fragment.bytes() {
            match self {
                Self::Leading if byte == b'{' => {
                    *self = Self::Object {
                        depth: 1,
                        in_string: false,
                        escaped: false,
                    };
                }
                Self::Leading | Self::Complete if json_whitespace(byte) => {}
                Self::Object {
                    in_string: true,
                    escaped,
                    ..
                } if *escaped => *escaped = false,
                Self::Object {
                    in_string, escaped, ..
                } if *in_string => match byte {
                    b'\\' => *escaped = true,
                    b'"' => *in_string = false,
                    _ => {}
                },
                Self::Object {
                    depth, in_string, ..
                } => match byte {
                    b'"' => *in_string = true,
                    b'{' => *depth += 1,
                    b'}' => {
                        *depth -= 1;
                        if *depth == 0 {
                            *self = Self::Complete;
                        }
                    }
                    _ => {}
                },
                Self::Leading | Self::Complete => *self = Self::Unknown,
                Self::Unknown => break,
            }
        }
    }
}

fn json_whitespace(byte: u8) -> bool {
    matches!(byte, b' ' | b'\t' | b'\r' | b'\n')
}

impl OpenMessage {
    fn can_switch(&self) -> bool {
        !matches!(self.open_block.as_ref().map(|b| &b.kind),
            Some(BlockKind::Tool { boundary, .. }) if !matches!(boundary, ObjectBoundary::Complete))
    }

    fn has_tool(&self, tool_id: &str) -> bool {
        matches!(self.open_block.as_ref().map(|b| &b.kind),
            Some(BlockKind::Tool { id: Some(id), .. }) if id.as_ref() == tool_id)
    }

    fn prose(&mut self, kind: Prose, fragment: &str, events: &mut Vec<Value>) {
        if !self.can_switch()
            && let Some(deferred) = &mut self.deferred
        {
            if deferred.fits(fragment.len(), false, true) {
                deferred.push_prose(kind, fragment);
                return;
            }
            self.degrade(DegradeReason::Budget, events);
        }
        if !matches!(self.open_block.as_ref().map(|b| &b.kind),
            Some(BlockKind::Prose(current)) if *current == kind)
        {
            self.start_prose(kind, events);
        }
        self.emit_prose(kind, fragment, events);
    }

    fn tool(
        &mut self,
        id: &str,
        name: &str,
        fragment: &str,
        is_final: bool,
        events: &mut Vec<Value>,
    ) {
        if self.deferred.is_none() {
            self.direct_tool(id, name, fragment, is_final, events);
            return;
        }
        if self.has_tool(id) {
            self.deferred.as_mut().unwrap().prose_run = false;
            self.emit_tool(fragment, events);
            if is_final {
                self.stop_block(events);
            }
            self.drain(false, events);
            return;
        }

        let blocked = !self.can_switch();
        let deferred = self.deferred.as_mut().unwrap();
        let reason = match deferred.tools.get(id) {
            // 已收口调用可能还有 JSON 尾部空白，无需重新开块。
            Some(None) if fragment.bytes().all(json_whitespace) => return,
            Some(Some(tool)) if tool.is_final && fragment.is_empty() && is_final => return,
            Some(None) => DegradeReason::ReusedToolId,
            Some(Some(tool)) if tool.is_final && !fragment.bytes().all(json_whitespace) => {
                DegradeReason::ReusedToolId
            }
            Some(Some(_)) => {
                if deferred.fits(fragment.len(), false, true) {
                    let tool = deferred.tools.get_mut(id).unwrap().as_mut().unwrap();
                    tool.fragments.push(fragment.to_owned());
                    tool.is_final |= is_final;
                    deferred.bytes += fragment.len();
                    deferred.events += 1;
                    deferred.prose_run = false;
                    return;
                }
                DegradeReason::Budget
            }
            None => {
                // 只有排队时才保留工具名和参数。ID 由表和块共享同一份字符串。
                let bytes = if blocked {
                    id.len()
                        .saturating_add(name.len())
                        .saturating_add(fragment.len())
                } else {
                    id.len()
                };
                if deferred.fits(bytes, true, blocked) {
                    let id: Arc<str> = Arc::from(id);
                    deferred.bytes += bytes;
                    deferred.prose_run = false;
                    if blocked {
                        deferred.events += 1;
                        deferred.queue.push_back(PendingBlock::Tool(id.clone()));
                        deferred.tools.insert(
                            id,
                            Some(QueuedTool {
                                name: name.to_owned(),
                                fragments: vec![fragment.to_owned()],
                                is_final,
                            }),
                        );
                    } else {
                        deferred.tools.insert(id.clone(), None);
                        self.start_tool(id, name, events);
                        self.emit_tool(fragment, events);
                        if is_final {
                            self.stop_block(events);
                        }
                    }
                    return;
                }
                DegradeReason::Budget
            }
        };
        self.degrade(reason, events);
        self.direct_tool(id, name, fragment, is_final, events);
    }

    fn direct_tool(
        &mut self,
        id: &str,
        name: &str,
        fragment: &str,
        is_final: bool,
        events: &mut Vec<Value>,
    ) {
        if id.len() > MAX_DEFERRED_BYTES {
            // 超长 ID 只随这一片的开始帧发出，不跨事件持有。
            self.start_block(
                BlockKind::Tool {
                    id: None,
                    boundary: ObjectBoundary::default(),
                },
                tool_content(id, name),
                events,
            );
            self.emit_tool(fragment, events);
            self.stop_block(events);
            return;
        }
        if !self.has_tool(id) {
            self.start_tool(Arc::from(id), name, events);
        }
        self.emit_tool(fragment, events);
        if is_final {
            self.stop_block(events);
        }
    }

    fn drain(&mut self, force: bool, events: &mut Vec<Value>) {
        while force || self.can_switch() {
            let Some(deferred) = &mut self.deferred else {
                break;
            };
            let Some(block) = deferred.queue.pop_front() else {
                break;
            };
            match block {
                PendingBlock::Prose(kind, fragments) => {
                    deferred.release(&fragments, 0);
                    self.start_prose(kind, events);
                    for fragment in fragments {
                        self.emit_prose(kind, fragment, events);
                    }
                    self.stop_block(events);
                }
                PendingBlock::Tool(id) => {
                    let tool = deferred.tools.get_mut(&id).unwrap().take().unwrap();
                    deferred.release(&tool.fragments, tool.name.len());
                    self.start_tool(id, &tool.name, events);
                    for fragment in tool.fragments {
                        self.emit_tool(fragment, events);
                    }
                    if tool.is_final {
                        self.stop_block(events);
                    }
                }
            }
        }
        if force {
            self.stop_block(events);
        }
    }

    fn degrade(&mut self, reason: DegradeReason, events: &mut Vec<Value>) {
        let detail = match reason {
            DegradeReason::Budget => "preview buffer limit exceeded",
            DegradeReason::ReusedToolId => "additional arguments after the tool call ended",
        };
        let _ = writeln!(
            std::io::stderr().lock(),
            "warning: stream-json preview may be split for {} ({detail}); use the final snapshot",
            self.id
        );
        self.drain(true, events);
        self.deferred = None;
    }

    fn start_prose(&mut self, kind: Prose, events: &mut Vec<Value>) {
        let content = match kind {
            Prose::Text => json!({"type": "text", "text": ""}),
            Prose::Thinking => json!({"type": "thinking", "thinking": ""}),
        };
        self.start_block(BlockKind::Prose(kind), content, events);
    }

    fn start_tool(&mut self, id: Arc<str>, name: &str, events: &mut Vec<Value>) {
        let content = tool_content(&id, name);
        self.start_block(
            BlockKind::Tool {
                id: Some(id),
                boundary: ObjectBoundary::default(),
            },
            content,
            events,
        );
    }

    fn start_block(&mut self, kind: BlockKind, content: Value, events: &mut Vec<Value>) {
        self.stop_block(events);
        let index = self.next_index;
        self.next_index += 1;
        self.open_block = Some(OpenBlock { index, kind });
        let mut event = json!({"type": "content_block_start", "index": index});
        event["content_block"] = content;
        events.push(event);
    }

    fn stop_block(&mut self, events: &mut Vec<Value>) {
        if let Some(block) = self.open_block.take() {
            events.push(json!({"type": "content_block_stop", "index": block.index}));
        }
    }

    fn emit_prose(&self, kind: Prose, fragment: impl Into<String>, events: &mut Vec<Value>) {
        let block = self.open_block.as_ref().unwrap();
        let (delta_type, field) = match kind {
            Prose::Text => ("text_delta", "text"),
            Prose::Thinking => ("thinking_delta", "thinking"),
        };
        events.push(block.delta(delta_type, field, fragment.into()));
    }

    fn emit_tool(&mut self, fragment: impl Into<String> + AsRef<str>, events: &mut Vec<Value>) {
        if fragment.as_ref().is_empty() {
            return;
        }
        let block = self.open_block.as_mut().unwrap();
        if self.deferred.is_some()
            && let BlockKind::Tool { boundary, .. } = &mut block.kind
        {
            boundary.advance(fragment.as_ref());
        }
        events.push(block.delta("input_json_delta", "partial_json", fragment.into()));
    }
}

fn tool_content(id: &str, name: &str) -> Value {
    json!({"type": "tool_use", "id": id, "name": name, "input": {}})
}

impl OpenBlock {
    fn delta(&self, kind: &str, field: &str, fragment: String) -> Value {
        let mut event =
            json!({"type": "content_block_delta", "index": self.index, "delta": {"type": kind}});
        event["delta"][field] = Value::String(fragment);
        event
    }
}

/// 流式帧状态机（渲染器持有）。
pub struct StreamState {
    open: Option<OpenMessage>,
    /// 最近已知的模型名——`message_start` 的占位（增量事件不携带模型名；
    /// 真值在快照帧里）。来源：`session_init` / `assistant_turn`。
    model: String,
}

impl StreamState {
    pub fn new() -> Self {
        Self {
            open: None,
            model: String::new(),
        }
    }

    /// 记住最近已知的模型名（`message_start` 占位用）。
    pub fn set_model(&mut self, model: &str) {
        self.model = model.to_string();
    }

    /// 在途消息的 id（快照帧复用它产出 `message.id`）。`None` = 无在途消息。
    pub fn current_id(&self) -> Option<&str> {
        self.open.as_ref().map(|m| m.id.as_str())
    }

    /// 文本增量 → 要发出的 SSE 事件。
    pub fn text(&mut self, content: &str) -> Vec<Value> {
        self.prose(Prose::Text, content)
    }

    /// reasoning（thinking）增量 → 要发出的 SSE 事件。
    pub fn reasoning(&mut self, content: &str) -> Vec<Value> {
        self.prose(Prose::Thinking, content)
    }

    fn prose(&mut self, kind: Prose, content: &str) -> Vec<Value> {
        let mut events = self.ensure_open();
        self.open
            .as_mut()
            .unwrap()
            .prose(kind, content, &mut events);
        events
    }

    /// 工具参数增量 → 要发出的 SSE 事件。
    ///
    /// `fragment` 是 provider 侧的增量切片，逐字映射到 `input_json_delta.partial_json`。
    /// `is_final` 收口该调用，或标记待发调用可以在输出末片后收口。
    pub fn tool_call(
        &mut self,
        tool_call_id: &str,
        tool_name: &str,
        fragment: &str,
        is_final: bool,
    ) -> Vec<Value> {
        if tool_call_id.is_empty() {
            return Vec::new();
        }
        let mut events = self.ensure_open();
        self.open
            .as_mut()
            .unwrap()
            .tool(tool_call_id, tool_name, fragment, is_final, &mut events);
        events
    }

    /// 收口在途消息：块 stop（若有打开块）→ `message_delta` → `message_stop`。
    ///
    /// `stop_reason` 传快照帧的同值（`Some`，非快照收口传 `None` → `null`）；
    /// `usage` 传快照帧的 usage（取 `output_tokens`，缺省 0）。无在途消息 =
    /// 空列表（幂等）。
    pub fn close_message(
        &mut self,
        stop_reason: Option<&str>,
        usage: Option<&Value>,
    ) -> Vec<Value> {
        let Some(mut open) = self.open.take() else {
            return Vec::new();
        };
        let mut events = Vec::new();
        open.drain(true, &mut events);
        events.push(json!({
            "type": "message_delta",
            "delta": {
                "stop_reason": stop_reason.map_or(Value::Null, |s| Value::String(s.to_string())),
                "stop_sequence": null,
            },
            // Anthropic 的 message_delta usage 只报 output_tokens；缺省补 0
            // （形状恒定——消费方按字段读）。
            "usage": {"output_tokens": output_tokens(usage)},
        }));
        events.push(json!({"type": "message_stop"}));
        events
    }

    // ── 内部 ──

    /// 确保有在途消息（首个增量时发 `message_start`）。
    fn ensure_open(&mut self) -> Vec<Value> {
        if self.open.is_some() {
            return Vec::new();
        }
        let id = mint_message_id();
        let start = json!({
            "type": "message_start",
            "message": {
                "id": id,
                "type": "message",
                "role": "assistant",
                "model": self.model,
                "content": [],
                "stop_reason": null,
                "stop_sequence": null,
                "usage": {"input_tokens": 0, "output_tokens": 0},
            },
        });
        self.open = Some(OpenMessage {
            id,
            open_block: None,
            next_index: 0,
            deferred: Some(Deferred::default()),
        });
        vec![start]
    }
}

impl Default for StreamState {
    fn default() -> Self {
        Self::new()
    }
}

/// 快照 usage 的 `output_tokens`（缺省 0）。
fn output_tokens(usage: Option<&Value>) -> i64 {
    usage
        .and_then(|u| u.get("output_tokens"))
        .and_then(Value::as_i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    //! 帧形状以 Anthropic SSE 的 `RawMessageStreamEvent` 为准（SDK 类型
    //! `BetaRawMessageStreamEvent`），状态机性质（开/切块、收口顺序、id）
    //! 逐条钉住。

    use super::*;

    /// 事件类型序列（断言帧序的骨架）。
    fn types(events: &[Value]) -> Vec<&str> {
        events
            .iter()
            .map(|e| e["type"].as_str().unwrap_or("<missing>"))
            .collect()
    }

    // ---- 逐 event 载荷形状 ----

    #[test]
    fn text_delta_opens_message_and_block_with_the_anthropic_shape() {
        let mut state = StreamState::new();
        state.set_model("test-model");

        let events = state.text("Hel");
        assert_eq!(
            types(&events),
            vec![
                "message_start",
                "content_block_start",
                "content_block_delta"
            ]
        );

        let start = &events[0];
        let message = &start["message"];
        assert_eq!(message["type"], "message");
        assert_eq!(message["role"], "assistant");
        assert_eq!(message["model"], "test-model");
        assert_eq!(message["content"], json!([]));
        assert_eq!(message["stop_reason"], Value::Null);
        assert_eq!(message["stop_sequence"], Value::Null);
        assert_eq!(
            message["usage"],
            json!({"input_tokens": 0, "output_tokens": 0})
        );
        let id = message["id"].as_str().unwrap();
        assert!(id.starts_with("msg_"), "{id}");
        assert_eq!(id.len(), 4 + 32, "msg_ + 32 hex: {id}");
        assert!(
            id[4..].chars().all(|c| c.is_ascii_hexdigit()),
            "id 是 uuid4().hex 形状: {id}"
        );

        assert_eq!(
            events[1],
            json!({"type": "content_block_start", "index": 0,
                   "content_block": {"type": "text", "text": ""}})
        );
        assert_eq!(
            events[2],
            json!({"type": "content_block_delta", "index": 0,
                   "delta": {"type": "text_delta", "text": "Hel"}})
        );

        // 同一消息的后续增量：不再开消息、不再开块。
        let events = state.text("lo");
        assert_eq!(types(&events), vec!["content_block_delta"]);
        assert_eq!(
            events[0],
            json!({"type": "content_block_delta", "index": 0,
                   "delta": {"type": "text_delta", "text": "lo"}})
        );
    }

    #[test]
    fn reasoning_delta_uses_the_thinking_shape() {
        let mut state = StreamState::new();

        let events = state.reasoning("hmm");
        assert_eq!(
            types(&events),
            vec![
                "message_start",
                "content_block_start",
                "content_block_delta"
            ]
        );
        assert_eq!(
            events[1],
            json!({"type": "content_block_start", "index": 0,
                   "content_block": {"type": "thinking", "thinking": ""}})
        );
        assert_eq!(
            events[2],
            json!({"type": "content_block_delta", "index": 0,
                   "delta": {"type": "thinking_delta", "thinking": "hmm"}})
        );
    }

    #[test]
    fn tool_call_delta_streams_input_json_verbatim() {
        let mut state = StreamState::new();

        let events = state.tool_call("call_1", "Bash", "{\"cmd", false);
        assert_eq!(
            types(&events),
            vec![
                "message_start",
                "content_block_start",
                "content_block_delta"
            ]
        );
        assert_eq!(
            events[1],
            json!({"type": "content_block_start", "index": 0,
                   "content_block": {"type": "tool_use", "id": "call_1", "name": "Bash", "input": {}}})
        );
        // 增量原样透传（provider 已切成增量，不重发、不重叠）。
        assert_eq!(
            events[2],
            json!({"type": "content_block_delta", "index": 0,
                   "delta": {"type": "input_json_delta", "partial_json": "{\"cmd"}})
        );
    }

    #[test]
    fn tool_call_is_final_closes_the_block() {
        let mut state = StreamState::new();
        state.tool_call("call_1", "Bash", "{\"cmd\": 1}", false);

        let events = state.tool_call("call_1", "Bash", "", true);
        assert_eq!(
            types(&events),
            vec!["content_block_stop"],
            "is_final + 空片段只收口（不产空 delta）: {events:?}"
        );
        assert_eq!(events[0], json!({"type": "content_block_stop", "index": 0}));
    }

    #[test]
    fn empty_tool_call_id_is_skipped_without_opening_anything() {
        let mut state = StreamState::new();
        assert!(state.tool_call("", "Bash", "{}", false).is_empty());
        assert!(state.current_id().is_none(), "不得开消息");
    }

    // ---- 块状态机 ----

    #[test]
    fn switching_type_closes_the_old_block_and_opens_a_new_index() {
        let mut state = StreamState::new();

        state.reasoning("think");
        let events = state.text("say");

        assert_eq!(
            types(&events),
            vec![
                "content_block_stop",
                "content_block_start",
                "content_block_delta"
            ],
            "thinking → text 必须切块: {events:?}"
        );
        assert_eq!(events[0], json!({"type": "content_block_stop", "index": 0}));
        assert_eq!(
            events[1],
            json!({"type": "content_block_start", "index": 1,
                   "content_block": {"type": "text", "text": ""}})
        );
        assert_eq!(events[2]["index"], 1);
    }

    #[test]
    fn switching_back_opens_a_fresh_index() {
        // A → B → A：Anthropic 的 index 是块身份，不复用。
        let mut state = StreamState::new();
        state.text("a");
        state.reasoning("b");
        let events = state.text("c");

        assert_eq!(
            types(&events),
            vec![
                "content_block_stop",
                "content_block_start",
                "content_block_delta"
            ]
        );
        assert_eq!(events[1]["index"], 2, "第三个块: {events:?}");
    }

    #[test]
    fn parallel_tool_calls_get_their_own_blocks() {
        let mut state = StreamState::new();
        state.tool_call("call_1", "Bash", "{}", false);
        let events = state.tool_call("call_2", "Read", "{\"path\": \"x\"}", false);

        assert_eq!(
            types(&events),
            vec![
                "content_block_stop",
                "content_block_start",
                "content_block_delta"
            ]
        );
        assert_eq!(events[1]["index"], 1);
        assert_eq!(events[1]["content_block"]["id"], "call_2");
        assert_eq!(events[1]["content_block"]["name"], "Read");
    }

    #[test]
    fn text_after_a_final_tool_block_opens_a_new_block() {
        let mut state = StreamState::new();
        state.tool_call("call_1", "Bash", "{}", true); // 块被 is_final 收口
        let events = state.text("after");

        assert_eq!(
            types(&events),
            vec!["content_block_start", "content_block_delta"],
            "已收口的块不复用: {events:?}"
        );
        assert_eq!(events[0]["index"], 1);
    }

    /// 长增量流不累积状态：1000 个 delta 只有一对 start/stop（无界缓冲防御）。
    #[test]
    fn many_deltas_do_not_accumulate_blocks() {
        let mut state = StreamState::new();
        let mut starts = 0;
        let mut stops = 0;
        for i in 0..1000 {
            for event in state.text(&format!("x{i}")) {
                match event["type"].as_str().unwrap() {
                    "content_block_start" => starts += 1,
                    "content_block_stop" => stops += 1,
                    _ => {}
                }
            }
        }
        assert_eq!((starts, stops), (1, 0), "只有一个打开块、一次开启");

        let close = state.close_message(None, None);
        assert_eq!(
            types(&close),
            vec!["content_block_stop", "message_delta", "message_stop"]
        );
        let mut starts = 0;
        for event in state.text("next message") {
            if event["type"] == "content_block_start" {
                starts += 1;
            }
        }
        assert_eq!(starts, 1, "新消息重新开块");
    }

    fn delta_fragments<'a>(events: &'a [Value], key: &str) -> Vec<&'a str> {
        events
            .iter()
            .filter_map(|event| event["delta"][key].as_str())
            .collect()
    }

    fn deferred(state: &StreamState) -> &Deferred {
        state.open.as_ref().unwrap().deferred.as_ref().unwrap()
    }

    #[test]
    fn queued_tools_wait_for_the_current_object_and_for_each_other() {
        let mut state = StreamState::new();
        let first = r#"{"file":[{"name":"}界\"#;
        let start = state.tool_call("A", "Read", first, false);
        assert_eq!(delta_fragments(&start, "partial_json"), [first]);
        assert!(state.reasoning("think").is_empty());
        assert!(state.tool_call("B", "Search", "{", false).is_empty());
        assert!(state.tool_call("C", "Read", "", true).is_empty());
        assert!(state.tool_call("C", "ignored", "", true).is_empty());
        let middle = r#""still }"}]"#;
        let events = state.tool_call("A", "ignored", middle, false);
        assert_eq!(types(&events), ["content_block_delta"]);
        assert_eq!(delta_fragments(&events, "partial_json"), [middle]);
        assert!(state.text("after tools").is_empty());

        let events = state.tool_call("A", "ignored", "}", false);
        assert_eq!(
            types(&events),
            [
                "content_block_delta",
                "content_block_stop",
                "content_block_start",
                "content_block_delta",
                "content_block_stop",
                "content_block_start",
                "content_block_delta"
            ]
        );
        assert_eq!(events[1]["index"], 0);
        assert_eq!(events[2]["content_block"]["type"], "thinking");
        assert_eq!(events[5]["content_block"]["name"], "Search");
        assert_eq!(delta_fragments(&events, "partial_json"), ["}", "{"]);
        assert!(serde_json::from_str::<Value>(&format!("{first}{middle}}}")).is_ok());
        assert!(state.tool_call("A", "Read", "  \r\n\t", false).is_empty());
        assert!(state.tool_call("A", "Read", "", true).is_empty());

        let events = state.tool_call("B", "changed", "}", false);
        assert_eq!(events[1]["index"], 2);
        assert_eq!(events[2]["content_block"]["id"], "C");
        assert_eq!(events[2]["content_block"]["input"], json!({}));
        assert_eq!(events[3]["index"], 3);
        assert_eq!(events[4]["content_block"]["type"], "text");
        assert_eq!(delta_fragments(&events, "text"), ["after tools"]);
        assert_eq!((deferred(&state).bytes, deferred(&state).events), (3, 0));
        assert!(state.tool_call("C", "Read", "", true).is_empty());
    }

    #[test]
    fn whitespace_or_unknown_boundaries_wait_for_final_or_message_close() {
        for args in [" \r\n", "[]", "{} trailing", "{\"unclosed"] {
            let mut state = StreamState::new();
            state.tool_call("A", "Read", args, false);
            assert!(state.tool_call("B", "Read", "{}", false).is_empty());
            assert!(state.text("queued").is_empty());
            let events = if args.trim().is_empty() {
                state.tool_call("A", "Read", "", true)
            } else {
                state.close_message(None, None)
            };
            assert_eq!(events[0]["type"], "content_block_stop");
            assert_eq!(events[0]["index"], 0);
            assert_eq!(events[1]["content_block"]["id"], "B");
            assert_eq!(delta_fragments(&events, "partial_json"), ["{}"]);
            assert_eq!(delta_fragments(&events, "text"), ["queued"]);
        }
    }

    #[test]
    fn deferred_prose_keeps_contiguous_segments() {
        let mut state = StreamState::new();
        state.tool_call("A", "Read", "{", false);
        assert!(state.text("one").is_empty());
        assert!(state.text(" two").is_empty());
        assert!(
            state
                .tool_call("A", "Read", " ", false)
                .iter()
                .all(|e| e["index"] == 0)
        );
        assert!(state.text("three").is_empty());
        let events = state.tool_call("A", "Read", "}", true);
        assert_eq!(delta_fragments(&events, "text"), ["one", " two", "three"]);
        let text_indices: Vec<_> = events
            .iter()
            .filter(|e| e["delta"]["type"] == "text_delta")
            .map(|e| e["index"].as_u64().unwrap())
            .collect();
        assert_eq!(text_indices, [1, 1, 2]);
    }

    #[test]
    fn deferred_byte_budget_counts_utf8_names_ids_and_prose_before_copying() {
        let mut state = StreamState::new();
        state.tool_call("A", "Read", "{", false);
        let name = "读";
        let id = "乙";
        let base = "x".repeat(MAX_DEFERRED_BYTES - 1 - 1 - id.len() - name.len());
        assert!(state.tool_call(id, name, &base, false).is_empty());
        assert_eq!(deferred(&state).bytes, MAX_DEFERRED_BYTES - 1);
        assert!(state.reasoning("y").is_empty());
        assert_eq!(deferred(&state).bytes, MAX_DEFERRED_BYTES);
        let events = state.text("z");
        assert_eq!(delta_fragments(&events, "partial_json"), [base.as_str()]);
        assert_eq!(delta_fragments(&events, "thinking"), ["y"]);
        assert_eq!(delta_fragments(&events, "text"), ["z"]);
        assert!(state.open.as_ref().unwrap().deferred.is_none());
    }

    #[test]
    fn deferred_event_budget_counts_empty_fragments() {
        let mut state = StreamState::new();
        state.tool_call("A", "Read", "{", false);
        for _ in 0..MAX_DEFERRED_EVENTS - 1 {
            assert!(state.tool_call("B", "Read", "", false).is_empty());
        }
        assert_eq!(deferred(&state).events, MAX_DEFERRED_EVENTS - 1);
        assert!(state.tool_call("B", "Read", "{", false).is_empty());
        assert_eq!(deferred(&state).events, MAX_DEFERRED_EVENTS);
        let events = state.tool_call("B", "Read", "}", true);
        assert_eq!(delta_fragments(&events, "partial_json"), ["{", "}"]);
        assert_eq!(
            events
                .iter()
                .filter(|event| event["type"] == "content_block_start")
                .count(),
            2
        );
        assert!(state.open.as_ref().unwrap().deferred.is_none());
    }

    #[test]
    fn tool_id_budget_includes_closed_calls_and_resets_for_the_next_message() {
        let mut state = StreamState::new();
        for i in 0..MAX_TOOL_IDS - 1 {
            state.tool_call(&i.to_string(), "Read", "", true);
        }
        assert_eq!(deferred(&state).tools.len(), MAX_TOOL_IDS - 1);
        state.tool_call("last", "Read", "", true);
        assert_eq!(deferred(&state).tools.len(), MAX_TOOL_IDS);
        assert!(state.tool_call("last", "Read", "", true).is_empty());
        let events = state.tool_call("over", "Read", "{}", true);
        assert_eq!(delta_fragments(&events, "partial_json"), ["{}"]);
        assert!(state.open.as_ref().unwrap().deferred.is_none());
        state.close_message(None, None);
        let events = state.tool_call("last", "Read", "{}", true);
        assert_eq!(events[1]["index"], 0);
        assert_eq!(deferred(&state).tools.len(), 1);
    }

    #[test]
    fn foreground_argument_fragments_do_not_use_the_deferred_byte_budget() {
        let mut state = StreamState::new();
        state.tool_call("A", "Read", "{\"s\":\"", false);
        let large = "界".repeat(MAX_DEFERRED_BYTES / 3 + 1);
        let events = state.tool_call("A", "Read", &large, false);
        assert_eq!(delta_fragments(&events, "partial_json"), [large.as_str()]);
        assert_eq!(deferred(&state).bytes, 1);
        assert!(state.tool_call("B", "Read", "{}", false).is_empty());
        let events = state.tool_call("A", "Read", "\"}", false);
        assert_eq!(delta_fragments(&events, "partial_json"), ["\"}", "{}"]);
    }

    #[test]
    fn non_whitespace_after_a_queued_final_degrades_without_replaying_prior_output() {
        let mut state = StreamState::new();
        state.tool_call("A", "Read", "{", false);
        assert!(state.tool_call("B", "Read", "{}", true).is_empty());
        let events = state.tool_call("B", "Read", "{\"retry\":true}", true);
        assert_eq!(
            delta_fragments(&events, "partial_json"),
            ["{}", "{\"retry\":true}"]
        );
        assert_eq!(events[0]["type"], "content_block_stop");
        assert_eq!(events[0]["index"], 0);
        assert!(state.open.as_ref().unwrap().deferred.is_none());
    }

    #[test]
    fn exact_limit_tool_id_can_stay_open() {
        let mut state = StreamState::new();
        let id = "x".repeat(MAX_DEFERRED_BYTES);
        let events = state.tool_call(&id, "Read", "{", false);
        assert_eq!(
            types(&events),
            [
                "message_start",
                "content_block_start",
                "content_block_delta"
            ]
        );
        drop(events);
        assert_eq!(deferred(&state).bytes, MAX_DEFERRED_BYTES);
        let events = state.tool_call(&id, "Read", "}", true);
        assert_eq!(
            types(&events),
            ["content_block_delta", "content_block_stop"]
        );
    }

    #[test]
    fn oversized_tool_id_never_survives_its_fragment_in_degraded_mode() {
        let mut state = StreamState::new();
        let id = "x".repeat(MAX_DEFERRED_BYTES + 1);
        for (index, fragment) in ["{", "}"].into_iter().enumerate() {
            let events = state.tool_call(&id, "Read", fragment, false);
            let block_events = if index == 0 {
                &events[1..]
            } else {
                &events[..]
            };
            assert_eq!(
                types(block_events),
                [
                    "content_block_start",
                    "content_block_delta",
                    "content_block_stop"
                ]
            );
            assert_eq!(block_events[0]["index"], index);
            assert_eq!(block_events[0]["content_block"]["id"], id.as_str());
            assert_eq!(delta_fragments(block_events, "partial_json"), [fragment]);
            drop(events);
            let message = state.open.as_ref().unwrap();
            assert!(message.deferred.is_none());
            assert!(message.open_block.is_none());
        }
    }

    // ---- 收口 ----

    #[test]
    fn close_message_emits_delta_and_stop_with_the_snapshot_values() {
        let mut state = StreamState::new();
        state.text("hi");
        let usage = json!({"input_tokens": 10, "output_tokens": 7, "cached_tokens": 0});

        let events = state.close_message(Some("tool_use"), Some(&usage));
        assert_eq!(
            types(&events),
            vec!["content_block_stop", "message_delta", "message_stop"]
        );
        assert_eq!(events[0], json!({"type": "content_block_stop", "index": 0}));
        assert_eq!(
            events[1],
            json!({"type": "message_delta",
                   "delta": {"stop_reason": "tool_use", "stop_sequence": null},
                   "usage": {"output_tokens": 7}})
        );
        assert_eq!(events[2], json!({"type": "message_stop"}));
    }

    #[test]
    fn close_message_without_snapshot_values_is_still_well_formed() {
        let mut state = StreamState::new();
        state.reasoning("cut");

        let events = state.close_message(None, None);
        assert_eq!(
            events[1],
            json!({"type": "message_delta",
                   "delta": {"stop_reason": null, "stop_sequence": null},
                   "usage": {"output_tokens": 0}})
        );
    }

    #[test]
    fn close_message_is_idempotent_and_closes_nothing_when_no_message() {
        let mut state = StreamState::new();
        assert!(state.close_message(None, None).is_empty());

        state.text("hi");
        assert!(!state.close_message(None, None).is_empty());
        assert!(state.close_message(None, None).is_empty(), "已收口 = no-op");
        assert!(state.current_id().is_none());
    }

    /// 已收口的块不被重复 stop（`is_final` 之后再收口消息只发 delta/stop）。
    #[test]
    fn closing_after_a_final_tool_block_skips_the_block_stop() {
        let mut state = StreamState::new();
        state.tool_call("call_1", "Bash", "{}", true);

        let events = state.close_message(Some("tool_use"), None);
        assert_eq!(
            types(&events),
            vec!["message_delta", "message_stop"],
            "块已由 is_final 收口: {events:?}"
        );
    }

    // ---- id 铸造与复用 ----

    #[test]
    fn each_message_gets_a_fresh_id() {
        let mut state = StreamState::new();
        state.text("first");
        let first = state.current_id().unwrap().to_string();

        state.close_message(None, None);
        state.text("second");
        let second = state.current_id().unwrap().to_string();

        assert_ne!(first, second, "两条消息两个 id");
        assert!(first.starts_with("msg_") && second.starts_with("msg_"));
    }

    #[test]
    fn id_is_stable_for_the_whole_message() {
        let mut state = StreamState::new();
        state.text("a");
        let id = state.current_id().unwrap().to_string();
        state.reasoning("b");
        state.tool_call("call_1", "Bash", "{}", false);
        assert_eq!(state.current_id(), Some(id.as_str()));
    }

    /// `message_start` 的 id 与 `current_id()`（快照帧复用值）逐字一致。
    #[test]
    fn message_start_id_matches_current_id() {
        let mut state = StreamState::new();
        let events = state.text("hi");
        let started = events[0]["message"]["id"].as_str().unwrap();
        assert_eq!(Some(started), state.current_id());
    }
}
