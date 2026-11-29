//! WingEvent enum and all associated types.
//!
//! Mirrors:
//!   - wing/event/base.py
//!   - wing/event/react.py
//!   - wing/event/state_change.py
//!   - wing/event/query_response.py

use std::collections::HashMap;

use serde::Deserialize;
use serde::Serialize;

use wing_api_client::models::SessionUsage;
use wing_api_client::models::{MediaRef, SessionListDelta};

// HTTP and WS share these nested payloads.
pub use wing_api_client::models::{AgentInfo, BranchTargetInfo, CommandInfo};

// ============================================================
// Shared / nested types
// ============================================================

/// Elapsed at the server when this execution timing was emitted or snapshotted.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct ToolExecutionTiming {
    pub elapsed_ms: u64,
    pub running: bool,
    pub timeout_secs: Option<f64>,
}

/// Common metadata present on every event.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EventMeta {
    /// UTC ISO-8601 timestamp string.
    pub created_at: String,
    /// Session this event belongs to. `#[serde(default)]` makes the tolerance
    /// explicit: the wire serializer strips null fields, so global events (no
    /// session) arrive without this key — serde already maps a missing
    /// `Option<T>` to `None`, this documents the intent.
    #[serde(default)]
    pub session_id: Option<String>,
    /// Unique request correlation id.
    pub request_id: String,
}

/// `#[serde(default = …)]` for the diff window's absolute start lines: an
/// absent field means "starts at line 1" — which is exactly what the
/// pre-windowing payloads (whole file, both sides from line 1) carried.
pub(crate) fn first_line() -> usize {
    1
}

/// Session runtime status — mirror of `wing/event/base.py::SessionStatus`.
///
/// The *authoritative* answer to "is a turn in flight" — carried by the
/// `sync_session` snapshot. Never infer that from uncommitted content: an LLM
/// call in flight (before its first finalized block) projects no content while
/// the turn is very much running.
///
/// Strict on purpose: the gateway sends this vocabulary and nothing else (CLI
/// and gateway ship as one version), so an unknown value is a version mismatch
/// and fails the decode instead of being papered over.
///
/// The same vocabulary describes `/api/session/list` rows ([`Self::parse`] —
/// the picker renders it); this is the single definition for both.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionStatus {
    /// Loaded nowhere — session-list vocabulary, never seen in a sync payload.
    Inactive,
    /// Loaded, no turn in flight.
    Idle,
    /// A turn is in flight.
    Working,
    /// A turn is in flight, blocked on user input (pending ask).
    Waiting,
}

impl SessionStatus {
    /// Parse the session-list row's status string.
    ///
    /// `None` for a value this build does not know: the list is a display-only
    /// surface, so how to show it is the caller's (rendering) decision — the
    /// sync payload's `status`, by contrast, is typed strictly.
    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "inactive" => Some(Self::Inactive),
            "idle" => Some(Self::Idle),
            "working" => Some(Self::Working),
            "waiting" => Some(Self::Waiting),
            _ => None,
        }
    }

    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Inactive => "inactive",
            Self::Idle => "idle",
            Self::Working => "working",
            Self::Waiting => "waiting",
        }
    }

    /// Whether a turn is in flight — the only question a mid-join subscriber
    /// asks of the snapshot. `waiting` counts: the turn runs, blocked on a
    /// pending ask (the live path keeps the spinner up for it too).
    pub fn turn_in_flight(self) -> bool {
        matches!(self, Self::Working | Self::Waiting)
    }
}

/// A selectable option in an Ask question: label + optional description.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AskOption {
    pub label: String,
    #[serde(default)]
    pub description: String,
}

/// A single question in a multi-question Ask event.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AskQuestion {
    pub id: String,
    pub question: String,
    /// Very short label rendered as the question tab (falls back to `id`).
    #[serde(default)]
    pub header: String,
    /// true = the user may toggle several options.
    #[serde(default, rename = "multiSelect")]
    pub multi_select: bool,
    /// Selectable options; empty = free-form only.
    #[serde(default)]
    pub options: Vec<AskOption>,
    /// Legacy plain-string choices (old gateway records) — normalized into
    /// `options` by `AskPanel::new`, kept for replay compatibility.
    #[serde(default)]
    pub choices: Vec<String>,
}

impl AskQuestion {
    /// Effective tab label: header, falling back to id.
    pub fn tab_label(&self) -> &str {
        if self.header.trim().is_empty() {
            &self.id
        } else {
            &self.header
        }
    }
}

/// `tool_media` 走共享的宽容解码（见 [`super::media::tolerant_media_array`]）。
///
/// 旧网关只发缺键、中间代理可能发 `null`：两种都与空表同价，一个真·非数组值静默忽略
/// （坏条目只丢该条，`tool_call_result` 整帧必须活下来——否则卡片永远停在 Pending）。
fn deserialize_tool_media<'de, D>(deserializer: D) -> Result<Vec<MediaRef>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    super::media::tolerant_media_array(deserializer, "tool_media", false)
}

/// A user input queued in the inbox, as broadcast and projected by snapshots.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QueuedUserMessage {
    pub origin_request_id: String,
    pub content: String,
    #[serde(default, deserialize_with = "super::media::user_media_refs")]
    pub media: Vec<MediaRef>,
}

/// Replay material shared by subscription snapshots and live history refreshes.
///
/// Project messages, uncommitted content, unfinished tools, then fact events.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionSnapshot {
    #[serde(default)]
    pub session_id: String,
    /// Committed Message projections (active chain).
    #[serde(default)]
    pub messages: Vec<serde_json::Value>,
    /// Ordered, uncommitted user inputs. Presence (even `[]`) signals
    /// support for the queue and commit event protocol.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_user_messages: Option<Vec<QueuedUserMessage>>,
    /// Single uncommitted assistant Message projection (finalized blocks of
    /// the in-progress turn) — rendered via the same `replay_messages` path
    /// as `messages`. Null when no turn is in progress.
    #[serde(default)]
    pub uncommitted: Option<serde_json::Value>,
    /// Unfinished tool calls' raw args fragments
    /// (`[{tool_call_id, tool_name, args_fragment}]`) — rendered via the
    /// live `ToolCallStream` branch (client-side partial parse).
    #[serde(default)]
    pub uncommitted_tools: Vec<serde_json::Value>,
    /// Durable fact-event nodes on the active chain (in chain order) —
    /// replay material for diff views and other message-projection gaps.
    #[serde(default)]
    pub events: Vec<serde_json::Value>,
    /// Session status at snapshot time — `working` / `waiting` mean a turn
    /// is in flight, `idle` / `inactive` mean none is.
    ///
    /// A mid-join subscriber takes its turn state from here and nowhere
    /// else: it can never hear the already-past `turn_started` (once-only
    /// live event, never replayed), and the uncommitted projections are not
    /// a substitute — between rounds, or while the first LLM call is still
    /// in flight, a turn runs with nothing finalized to project.
    ///
    /// Required: the snapshot MUST state the turn state (CLI and gateway
    /// ship as one version, so it is always on the wire; a missing or
    /// unknown value is a protocol error, not a case to guess around).
    pub status: SessionStatus,
    /// When the current turn started (UTC ISO-8601) — restores elapsed time
    /// on resume instead of recounting from the resume moment. Null when no
    /// turn is in progress.
    #[serde(default)]
    pub turn_started_at: Option<String>,
    #[serde(default)]
    pub tool_execution_timings: HashMap<String, ToolExecutionTiming>,
    /// Boxed: the agent snapshot is the largest inline payload of this
    /// variant — boxing keeps `WingEvent` small (clippy large_enum_variant).
    #[serde(default)]
    pub agent: Option<Box<AgentInfo>>,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub draft: Option<String>,
    /// 快照时刻的会话用量账本——前端累计的**基线**（快照之后的 live
    /// 增量恰好是它未包含的部分；HTTP `/api/session/info` 的快照与 WS 帧
    /// 无跨通道定序，不能拿来做基线）。旧网关不带 → None（按零基线）。
    #[serde(default)]
    pub usage: Option<SessionUsage>,
    #[serde(flatten)]
    pub meta: EventMeta,
}

// ============================================================
// WingEvent — the main event enum
// ============================================================

/// Gateway event frames, including connection-scoped list updates without event metadata.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum WingEvent {
    // ---- base ----
    /// Error event.
    #[serde(rename = "error")]
    Error {
        message: String,
        #[serde(default = "default_status_code")]
        status_code: i32,
        error_code: Option<String>,
        detail: Option<String>,
        #[serde(flatten)]
        meta: EventMeta,
    },

    /// Request delivered confirmation.
    #[serde(rename = "delivered")]
    Delivered {
        #[serde(flatten)]
        meta: EventMeta,
    },

    /// One-shot notice (retry in progress, degradation, …).
    ///
    /// Mirrors `wing/event/base.py::NoticeEvent`. It is **not** an error and
    /// **not** an end-of-turn signal: the TUI renders it as a system message
    /// and keeps the turn running (unlike `Error`, which finishes the turn).
    /// Broadcast-only (`persist=false`) — never replayed from history.
    #[serde(rename = "notice")]
    Notice {
        /// `info` | `warning` | `error` (unknown values degrade to `info`).
        #[serde(default = "default_notice_level")]
        level: String,
        #[serde(default)]
        message: String,
        /// Retry progress (1-based attempt); absent for other notices.
        #[serde(default)]
        attempt: Option<i64>,
        #[serde(default)]
        max_attempts: Option<i64>,
        /// Backoff before the next attempt, in seconds.
        #[serde(default)]
        retry_in_s: Option<f64>,
        #[serde(flatten)]
        meta: EventMeta,
    },

    #[serde(rename = "session_list_changed")]
    SessionListChanged(SessionListDelta),

    #[serde(rename = "session_list_reset")]
    SessionListReset {
        /// Missing if an invalid list frame could not be associated with a generation.
        generation: Option<u64>,
    },

    // ---- react ----
    /// Assistant text output (streaming chunks).
    #[serde(rename = "text")]
    Text {
        content: String,
        #[serde(flatten)]
        meta: EventMeta,
    },

    /// Reasoning / thinking output.
    #[serde(rename = "reasoning")]
    Reasoning {
        content: String,
        #[serde(flatten)]
        meta: EventMeta,
    },

    /// Tool call initiated.
    #[serde(rename = "tool_call")]
    ToolCall {
        tool_name: String,
        tool_args: serde_json::Value,
        tool_call_id: String,
        #[serde(flatten)]
        meta: EventMeta,
    },

    /// Streaming tool call args fragment (during LLM generation).
    ///
    /// Carries the incremental raw args text emitted since the last event
    /// for this call (the first event carries the full prefix accumulated
    /// so far). Clients accumulate fragments into a buffer and parse it
    /// locally for rendering — the backend never parses partial args.
    /// `ToolCall` (authoritative parsed args) follows at execution start.
    #[serde(rename = "tool_call_stream")]
    ToolCallStream {
        tool_call_id: String,
        tool_name: String,
        #[serde(default)]
        args_fragment: String,
        #[serde(default)]
        is_final: bool,
        #[serde(flatten)]
        meta: EventMeta,
    },

    /// Timing at the start or end of a tool's execution boundary.
    #[serde(rename = "tool_execution_timing")]
    ToolExecutionTiming {
        tool_call_id: String,
        timing: ToolExecutionTiming,
        #[serde(flatten)]
        meta: EventMeta,
    },

    /// Tool call result.
    #[serde(rename = "tool_call_result")]
    ToolCallResult {
        tool_name: String,
        tool_args: serde_json::Value,
        tool_call_id: String,
        tool_result: String,
        tool_success: bool,
        #[serde(default)]
        model: String,
        /// 工具产生的媒体引用（如 ReadImage 的图片）——追加属性。
        /// 旧网关不返回该键；null / 单条畸形都容忍（见 `deserialize_tool_media`）。
        #[serde(default, deserialize_with = "deserialize_tool_media")]
        tool_media: Vec<MediaRef>,
        #[serde(flatten)]
        meta: EventMeta,
    },

    /// LLM call metrics.
    #[serde(rename = "llm_call_metrics")]
    LlmCallMetrics {
        #[serde(default)]
        model: String,
        prompt_tokens: i64,
        completion_tokens: i64,
        cached_tokens: i64,
        first_chunk_rt_ms: f64,
        tokens_per_sec: f64,
        /// Termination cause (end_turn / max_tokens / tool_use / stop / length).
        #[serde(default)]
        stop_reason: Option<String>,
        /// 理论可命中 token（缓存账本探针；旧网关 / 无参照 → None）。
        #[serde(default)]
        cache_expected_tokens: Option<i64>,
        /// 归因判定（`hit` / `prefix_broken` / …；空串 = 未计算）。
        #[serde(default)]
        cache_verdict: String,
        /// 分叉点的 label（空串 = 无分叉）。
        #[serde(default)]
        cache_diverged: String,
        #[serde(flatten)]
        meta: EventMeta,
    },

    /// Agent asks the user a question.
    #[serde(rename = "ask")]
    Ask {
        /// Correlation id — echo back via send_message to resolve this ask's
        /// feedback waiter (distinguishes replies under concurrent asks).
        #[serde(default)]
        tool_call_id: String,
        /// Multi-question format (AskUserQuestion tool).
        #[serde(default)]
        questions: Vec<AskQuestion>,
        /// Legacy single-question (Bash dangerous command confirmation).
        #[serde(default)]
        question: String,
        #[serde(default)]
        choices: Vec<String>,
        /// When true, the user must pick from choices (selection menu).
        #[serde(default)]
        required: bool,
        #[serde(flatten)]
        meta: EventMeta,
    },

    /// Turn completed.
    #[serde(rename = "done")]
    Done {
        #[serde(flatten)]
        meta: EventMeta,
    },

    /// Agent turn started — emitted when the agent begins processing a message.
    /// Unlike Delivered (transport ack), this only fires for actual agent turns,
    /// not magic commands.
    #[serde(rename = "turn_started")]
    TurnStarted {
        #[serde(flatten)]
        meta: EventMeta,
    },

    /// Per-request acceptance for legacy clients and usage accounting.
    #[serde(rename = "user_message_accepted")]
    UserMessageAccepted {
        content: String,
        origin_request_id: String,
        #[serde(flatten)]
        meta: EventMeta,
    },

    /// A user input has entered the inbox.
    #[serde(rename = "user_message_queued")]
    UserMessageQueued {
        #[serde(flatten)]
        message: QueuedUserMessage,
        #[serde(flatten)]
        meta: EventMeta,
    },

    /// The final user message written to history for a batch of inputs.
    #[serde(rename = "user_message_committed")]
    UserMessageCommitted {
        message_uuid: String,
        origin_request_ids: Vec<String>,
        content: String,
        #[serde(default, deserialize_with = "super::media::user_media_refs")]
        media: Vec<MediaRef>,
        #[serde(flatten)]
        meta: EventMeta,
    },

    /// A batch left the inbox but could not be committed.
    #[serde(rename = "user_messages_dropped")]
    UserMessagesDropped {
        origin_request_ids: Vec<String>,
        #[serde(flatten)]
        meta: EventMeta,
    },

    /// Diff content for file edits.
    ///
    /// `tool_call_id` correlates the diff with the tool call that produced
    /// it (Write/Edit) so the TUI can anchor the Diff cell
    /// directly after its ToolCall cell under concurrent (out-of-order)
    /// execution. Empty for older gateways — falls back to append.
    ///
    /// The payload is a **window**: `old_text` / `new_text` carry the changed
    /// region ± context lines (Edit), or the full content (Write /
    /// new files). `old_start_line` / `new_start_line` are the 1-based
    /// absolute line numbers of the window's first line in the old / new
    /// revision — the TUI renders the given rows verbatim and uses these for
    /// the gutter and the `@@` header. Absent (old gateway, old session) →
    /// line 1, which is correct for the pre-windowing full-file payloads.
    #[serde(rename = "diff_content")]
    DiffContent {
        path: String,
        old_text: Option<String>,
        new_text: String,
        #[serde(default = "first_line")]
        old_start_line: usize,
        #[serde(default = "first_line")]
        new_start_line: usize,
        #[serde(default)]
        tool_call_id: String,
        #[serde(flatten)]
        meta: EventMeta,
    },

    // ---- state_change ----
    /// Session snapshot for subscription and explicit history restoration.
    #[serde(rename = "sync_session")]
    SyncSession(SessionSnapshot),

    /// Authoritative live history refresh for clients that rebuild their transcript.
    #[serde(rename = "session_history_refreshed")]
    SessionHistoryRefreshed(SessionSnapshot),

    /// Session state changed — unified event for model/thinking/yolo/title/agent updates.
    #[serde(rename = "session_state_changed")]
    SessionStateChanged {
        model: Option<String>,
        /// 模型的**引用词**（∈ 配置声明的 id 空间）；不可用时省略 / null。
        /// 前端的选择态 / 匹配以它为准（展示可回落 `model`）。
        #[serde(default)]
        model_id: Option<String>,
        /// 当前模型的 provider 名（运行期事实；与 `model` / `model_id` 同刻下发）。
        #[serde(default)]
        provider_name: Option<String>,
        /// Declared display label for `model`; same clock as `model` (absent
        /// when the model is unchanged / has no declaration).
        #[serde(default)]
        model_display_name: Option<String>,
        thinking: Option<bool>,
        reasoning_effort: Option<String>,
        yolo: Option<bool>,
        title: Option<String>,
        agent: Option<String>,
        #[serde(flatten)]
        meta: EventMeta,
    },

    /// 配置变更广播（网关的 `SettingsChangedEvent`）。
    ///
    /// `target = EventTarget(scope="global")`：所有客户端都收得到，包括**另一个客户端**
    /// 的保存。面板据此做指纹比对（相同 = 自己刚保存的那一次，不警告；不同 = 别人改了，
    /// 顶部横幅「按 R 重新载入」），不做"是不是我触发的"的猜测。
    ///
    /// 旧网关不发这个事件 → `#[serde(default)]` 让每个字段都可缺席（本变体只在
    /// 事件真的到达时才被构造）。
    #[serde(rename = "settings_changed")]
    SettingsChanged {
        /// 变更的规范路径列表。
        #[serde(default)]
        changed: Vec<String>,
        /// 其中生效域为 `restart` 的路径（回执据此提示「Ctrl+R 立即重启」）。
        #[serde(default)]
        restart_required: Vec<String>,
        /// 这次保存是否让网关从 setup mode 就地转入正常模式。
        #[serde(default)]
        setup_mode_exited: bool,
        /// 落盘后的新指纹（乐观并发的凭据）。
        #[serde(default)]
        fingerprint: String,
        #[serde(flatten)]
        meta: EventMeta,
    },

    /// Agent interrupted.
    #[serde(rename = "interrupted")]
    Interrupted {
        /// Pending client requests the interrupt discarded from the agent
        /// inbox (queue order). `None` = legacy gateway that predates the
        /// field — frontends then fall back to discarding every pending
        /// message (the historical behavior); `Some` lists exactly what was
        /// dropped, so messages that arrived while the interrupt was in
        /// flight are kept pending.
        #[serde(default)]
        dropped_request_ids: Option<Vec<String>>,
        #[serde(flatten)]
        meta: EventMeta,
    },

    /// Context compaction completed.
    #[serde(rename = "compact_done")]
    CompactDone {
        original_tokens: i64,
        compressed_tokens: i64,
        #[serde(default)]
        model: String,
        #[serde(flatten)]
        meta: EventMeta,
    },

    // ---- query_response ----
    /// Context usage statistics.
    #[serde(rename = "context_stats")]
    ContextStats {
        message_count: i64,
        total_tokens: i64,
        #[serde(default)]
        context_window_tokens: i64,
        #[serde(default)]
        system_prompt_parts: Vec<String>,
        #[serde(flatten)]
        meta: EventMeta,
    },

    /// Branch targets for /rewind and /fork.
    #[serde(rename = "branch_targets")]
    BranchTargets {
        #[serde(default)]
        targets: Vec<BranchTargetInfo>,
        #[serde(flatten)]
        meta: EventMeta,
    },

    // ---- turn-level events (for stdio / SDK consumers) ----
    /// Turn-level assistant message (complete, not streaming).
    #[serde(rename = "assistant_turn")]
    AssistantTurn {
        #[serde(default)]
        uuid: String,
        content_blocks: Vec<serde_json::Value>,
        #[serde(default)]
        model: String,
        stop_reason: Option<String>,
        usage: Option<serde_json::Value>,
        #[serde(flatten)]
        meta: EventMeta,
    },

    /// Turn-level tool result.
    #[serde(rename = "tool_result_turn")]
    ToolResultTurn {
        #[serde(default)]
        uuid: String,
        tool_use_id: String,
        tool_name: String,
        content: String,
        #[serde(default)]
        is_error: bool,
        #[serde(flatten)]
        meta: EventMeta,
    },

    /// Turn-level final result of the entire agent loop.
    #[serde(rename = "turn_result")]
    TurnResult {
        #[serde(default)]
        uuid: String,
        #[serde(default = "default_subtype")]
        subtype: String,
        #[serde(default)]
        is_error: bool,
        result: Option<String>,
        #[serde(default)]
        num_turns: i64,
        #[serde(default)]
        duration_ms: i64,
        usage: Option<serde_json::Value>,
        #[serde(default)]
        errors: Vec<String>,
        #[serde(flatten)]
        meta: EventMeta,
    },

    // ---- session init (for stdio mode) ----
    /// Session initialization event — emitted on subscribe/fork.
    /// Carries authoritative session state for stdio consumers.
    #[serde(rename = "session_init")]
    SessionInit {
        #[serde(default)]
        uuid: String,
        #[serde(default)]
        tools: Vec<String>,
        #[serde(default)]
        model: String,
        #[serde(default = "default_permission_mode")]
        permission_mode: String,
        #[serde(default)]
        cwd: String,
        #[serde(flatten)]
        meta: EventMeta,
    },

    /// Catch-all for unknown event types — prevents deserialization failures
    /// when wing adds new event types.
    #[serde(other)]
    Unknown,
}

fn default_status_code() -> i32 {
    500
}

fn default_subtype() -> String {
    "success".into()
}

fn default_permission_mode() -> String {
    "default".into()
}

/// Missing `level` on a notice degrades to the weakest signal.
fn default_notice_level() -> String {
    "info".into()
}

impl WingEvent {
    pub(crate) fn list_reset_on_parse_failure(value: &serde_json::Value) -> Option<Self> {
        match value.get("type")?.as_str()? {
            "session_list_changed" | "session_list_reset" => Some(Self::SessionListReset {
                generation: value.get("generation").and_then(serde_json::Value::as_u64),
            }),
            _ => None,
        }
    }

    /// Decode one session-history event payload (a chain event record).
    ///
    /// Gateway history includes metadata from `wire_dump`. Replay accepts
    /// absent or null metadata and tool call IDs as empty strings in old records.
    /// Unknown types decode to `Unknown`. Replay callers skip known types
    /// whose payloads fail to decode.
    pub fn from_history_value(value: &serde_json::Value) -> Result<Self, serde_json::Error> {
        const META: [&str; 2] = ["created_at", "request_id"];
        const TOOL_CALL_ID: &str = "tool_call_id";
        let Some(obj) = value.as_object() else {
            return Self::deserialize(value);
        };
        let missing = |key| obj.get(key).is_none_or(serde_json::Value::is_null);
        let kind = obj.get("type").and_then(serde_json::Value::as_str);
        // These fact events either ignore the ID or default it when absent.
        // Select the path before decoding: media deserializers can log warnings.
        let needs_tool_id = match kind {
            Some("interrupted" | "error" | "compact_done") => false,
            Some("ask" | "diff_content") => obj
                .get(TOOL_CALL_ID)
                .is_some_and(serde_json::Value::is_null),
            _ => missing(TOOL_CALL_ID),
        };
        if !needs_tool_id && !META.into_iter().any(missing) {
            return Self::deserialize(value);
        }

        let mut normalized = value.clone();
        for key in META
            .into_iter()
            .chain([TOOL_CALL_ID])
            .filter(|&key| missing(key))
        {
            normalized[key] = serde_json::Value::String(String::new());
        }
        Self::deserialize(&normalized)
    }

    /// Returns the `type` discriminator string for this event.
    pub fn event_type(&self) -> &'static str {
        match self {
            Self::Error { .. } => "error",
            Self::Delivered { .. } => "delivered",
            Self::Notice { .. } => "notice",
            Self::Text { .. } => "text",
            Self::Reasoning { .. } => "reasoning",
            Self::ToolCall { .. } => "tool_call",
            Self::ToolCallStream { .. } => "tool_call_stream",
            Self::ToolExecutionTiming { .. } => "tool_execution_timing",
            Self::ToolCallResult { .. } => "tool_call_result",
            Self::LlmCallMetrics { .. } => "llm_call_metrics",
            Self::Ask { .. } => "ask",
            Self::Done { .. } => "done",
            Self::TurnStarted { .. } => "turn_started",
            Self::UserMessageAccepted { .. } => "user_message_accepted",
            Self::UserMessageQueued { .. } => "user_message_queued",
            Self::UserMessageCommitted { .. } => "user_message_committed",
            Self::UserMessagesDropped { .. } => "user_messages_dropped",
            Self::DiffContent { .. } => "diff_content",
            Self::SyncSession(_) => "sync_session",
            Self::SessionHistoryRefreshed(_) => "session_history_refreshed",
            Self::SessionStateChanged { .. } => "session_state_changed",
            Self::SettingsChanged { .. } => "settings_changed",
            Self::Interrupted { .. } => "interrupted",
            Self::CompactDone { .. } => "compact_done",
            Self::ContextStats { .. } => "context_stats",
            Self::BranchTargets { .. } => "branch_targets",
            Self::AssistantTurn { .. } => "assistant_turn",
            Self::ToolResultTurn { .. } => "tool_result_turn",
            Self::TurnResult { .. } => "turn_result",
            Self::SessionInit { .. } => "session_init",
            Self::SessionListChanged(_) => "session_list_changed",
            Self::SessionListReset { .. } => "session_list_reset",
            Self::Unknown => "unknown",
        }
    }

    /// Returns a reference to the event metadata, if this is a known variant.
    pub fn meta(&self) -> Option<&EventMeta> {
        match self {
            Self::Error { meta, .. }
            | Self::Delivered { meta, .. }
            | Self::Notice { meta, .. }
            | Self::Text { meta, .. }
            | Self::Reasoning { meta, .. }
            | Self::ToolCall { meta, .. }
            | Self::ToolCallStream { meta, .. }
            | Self::ToolExecutionTiming { meta, .. }
            | Self::ToolCallResult { meta, .. }
            | Self::LlmCallMetrics { meta, .. }
            | Self::Ask { meta, .. }
            | Self::Done { meta, .. }
            | Self::TurnStarted { meta, .. }
            | Self::UserMessageAccepted { meta, .. }
            | Self::UserMessageQueued { meta, .. }
            | Self::UserMessageCommitted { meta, .. }
            | Self::UserMessagesDropped { meta, .. }
            | Self::DiffContent { meta, .. }
            | Self::SessionStateChanged { meta, .. }
            | Self::SettingsChanged { meta, .. }
            | Self::Interrupted { meta, .. }
            | Self::CompactDone { meta, .. }
            | Self::ContextStats { meta, .. }
            | Self::BranchTargets { meta, .. }
            | Self::AssistantTurn { meta, .. }
            | Self::ToolResultTurn { meta, .. }
            | Self::TurnResult { meta, .. }
            | Self::SessionInit { meta, .. } => Some(meta),
            Self::SyncSession(snapshot) | Self::SessionHistoryRefreshed(snapshot) => {
                Some(&snapshot.meta)
            }
            Self::SessionListChanged(_) | Self::SessionListReset { .. } | Self::Unknown => None,
        }
    }

    /// Returns the session this event belongs to, if present.
    ///
    /// Snapshots carry a named `session_id`, which serde consumes before
    /// deserializing the flattened metadata.
    pub fn session_id(&self) -> Option<&str> {
        match self {
            Self::SyncSession(snapshot) | Self::SessionHistoryRefreshed(snapshot) => {
                (!snapshot.session_id.is_empty()).then_some(snapshot.session_id.as_str())
            }
            _ => self.meta().and_then(|m| m.session_id.as_deref()),
        }
    }

    /// Returns the request_id from the event meta.
    pub fn request_id(&self) -> Option<&str> {
        self.meta().map(|m| m.request_id.as_str())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deserialize_text_event() {
        let json = r#"{
            "type": "text",
            "content": "Hello world",
            "created_at": "2025-01-01T00:00:00",
            "session_id": "abc123",
            "request_id": "req1"
        }"#;
        let event: WingEvent = serde_json::from_str(json).unwrap();
        assert!(matches!(event, WingEvent::Text { ref content, .. } if content == "Hello world"));
        assert_eq!(event.event_type(), "text");
        assert_eq!(event.session_id(), Some("abc123"));
    }

    #[test]
    fn deserialize_tool_call_event() {
        let json = r#"{
            "type": "tool_call",
            "tool_name": "Bash",
            "tool_args": {"command": "ls"},
            "tool_call_id": "tc_1",
            "created_at": "2025-01-01T00:00:00",
            "session_id": "abc123",
            "request_id": "req2"
        }"#;
        let event: WingEvent = serde_json::from_str(json).unwrap();
        assert!(matches!(event, WingEvent::ToolCall { ref tool_name, .. } if tool_name == "Bash"));
    }

    #[test]
    fn deserialize_interrupted_event() {
        // 旧网关：不带 dropped_request_ids → None（前端回落"全部丢弃"）。
        let json = r#"{
            "type": "interrupted",
            "created_at": "2025-01-01T00:00:00",
            "session_id": "abc123",
            "request_id": "req5"
        }"#;
        let event: WingEvent = serde_json::from_str(json).unwrap();
        match event {
            WingEvent::Interrupted {
                dropped_request_ids,
                ..
            } => assert_eq!(dropped_request_ids, None),
            _ => panic!("expected Interrupted"),
        }

        // 新网关：显式列出被放弃的 request_id。
        let json = r#"{
            "type": "interrupted",
            "dropped_request_ids": ["req-a", "req-b"],
            "created_at": "2025-01-01T00:00:00",
            "session_id": "abc123",
            "request_id": "req6"
        }"#;
        let event: WingEvent = serde_json::from_str(json).unwrap();
        match event {
            WingEvent::Interrupted {
                dropped_request_ids,
                ..
            } => assert_eq!(
                dropped_request_ids,
                Some(vec!["req-a".to_string(), "req-b".to_string()])
            ),
            _ => panic!("expected Interrupted"),
        }
    }

    #[test]
    fn deserialize_session_state_changed_event() {
        let json = r#"{
            "type": "session_state_changed",
            "model": "gpt-4o",
            "thinking": true,
            "created_at": "2025-01-01T00:00:00",
            "session_id": "abc123",
            "request_id": "req3"
        }"#;
        let event: WingEvent = serde_json::from_str(json).unwrap();
        match event {
            WingEvent::SessionStateChanged {
                model,
                model_id,
                provider_name,
                model_display_name,
                thinking,
                yolo,
                title,
                agent,
                ..
            } => {
                assert_eq!(model, Some("gpt-4o".to_string()));
                assert_eq!(
                    model_id, None,
                    "old gateway payload (no field) must deserialize to None"
                );
                assert_eq!(provider_name, None);
                assert_eq!(
                    model_display_name, None,
                    "old gateway payload (no field) must deserialize to None"
                );
                assert_eq!(thinking, Some(true));
                assert_eq!(yolo, None);
                assert_eq!(title, None);
                assert_eq!(agent, None);
            }
            _ => panic!("expected SessionStateChanged"),
        }
    }

    #[test]
    fn deserialize_session_state_changed_with_model_identity() {
        // New gateway: the reference word, the provider fact and the display
        // label all travel with the model value.
        let json = r#"{
            "type": "session_state_changed",
            "model": "dfmodel-2026",
            "model_id": "ds-flash",
            "provider_name": "qoder",
            "model_display_name": "DeepSeek-Flash",
            "created_at": "2025-01-01T00:00:00",
            "session_id": "abc123",
            "request_id": "req4"
        }"#;
        let event: WingEvent = serde_json::from_str(json).unwrap();
        match event {
            WingEvent::SessionStateChanged {
                model,
                model_id,
                provider_name,
                model_display_name,
                ..
            } => {
                assert_eq!(model.as_deref(), Some("dfmodel-2026"));
                assert_eq!(model_id.as_deref(), Some("ds-flash"));
                assert_eq!(provider_name.as_deref(), Some("qoder"));
                assert_eq!(model_display_name.as_deref(), Some("DeepSeek-Flash"));
            }
            _ => panic!("expected SessionStateChanged"),
        }
    }

    #[test]
    fn deserialize_notice_event() {
        // Full shape (retry notice).
        let json = r#"{
            "type": "notice",
            "level": "warning",
            "message": "generate 调用失败 (1/3): TimeoutError: stalled, 6s 后重试",
            "attempt": 1,
            "max_attempts": 3,
            "retry_in_s": 6.0,
            "created_at": "2025-01-01T00:00:00",
            "session_id": "abc123",
            "request_id": "req-notice"
        }"#;
        let event: WingEvent = serde_json::from_str(json).unwrap();
        match &event {
            WingEvent::Notice {
                level,
                message,
                attempt,
                max_attempts,
                retry_in_s,
                ..
            } => {
                assert_eq!(level, "warning");
                assert!(message.contains("stalled"));
                assert_eq!(*attempt, Some(1));
                assert_eq!(*max_attempts, Some(3));
                assert_eq!(*retry_in_s, Some(6.0));
            }
            other => panic!("expected Notice, got {other:?}"),
        }
        assert_eq!(event.event_type(), "notice");
        assert_eq!(event.session_id(), Some("abc123"));
    }

    #[test]
    fn deserialize_notice_event_minimal() {
        // Only the level/message matter — every other field must be optional
        // (older/newer gateways, null-stripped wire frames).
        let json = r#"{
            "type": "notice",
            "message": "degraded",
            "created_at": "2025-01-01T00:00:00",
            "request_id": "req5"
        }"#;
        let event: WingEvent = serde_json::from_str(json).unwrap();
        match &event {
            WingEvent::Notice {
                level,
                attempt,
                max_attempts,
                retry_in_s,
                ..
            } => {
                assert_eq!(level, "info", "missing level degrades to info");
                assert_eq!(*attempt, None);
                assert_eq!(*max_attempts, None);
                assert_eq!(*retry_in_s, None);
            }
            other => panic!("expected Notice, got {other:?}"),
        }
    }

    #[test]
    fn deserialize_unknown_event() {
        let json = r#"{
            "type": "some_future_event",
            "created_at": "2025-01-01T00:00:00",
            "session_id": "abc123",
            "request_id": "req4"
        }"#;
        let event: WingEvent = serde_json::from_str(json).unwrap();
        assert!(matches!(event, WingEvent::Unknown));
        assert_eq!(event.event_type(), "unknown");
    }

    #[test]
    fn branch_targets_keep_default_and_explicit_roles_on_the_wire() {
        let event: WingEvent = serde_json::from_value(serde_json::json!({
            "type": "branch_targets",
            "created_at": "2026-01-01T00:00:00",
            "request_id": "req-branches",
            "targets": [
                {"uuid": "u1", "content": "question", "future_field": true},
                {"uuid": "u2", "content": "answer", "role": "assistant"},
            ],
        }))
        .unwrap();
        let encoded = serde_json::to_value(&event).unwrap();
        assert_eq!(
            encoded["targets"],
            serde_json::json!([
                {"uuid": "u1", "content": "question", "role": "user"},
                {"uuid": "u2", "content": "answer", "role": "assistant"},
            ])
        );
    }

    #[test]
    fn sync_session_agent_provider_name_tolerated_and_roundtripped() {
        // An agent payload without provider_name / model_display_name → None, no error.
        let legacy = r#"{
            "type": "sync_session",
            "session_id": "s1",
            "status": "idle",
            "messages": [],
            "uncommitted": null,
            "uncommitted_tools": [],
            "events": [],
            "agent": {
                "model_name": "gpt-4",
                "system_prompt": null,
                "tools": [],
                "skills": [],
                "rules": [],
                "workspace": null
            },
            "created_at": "2026-01-01T00:00:00+00:00",
            "request_id": "req-agent-1"
        }"#;
        let event: WingEvent = serde_json::from_str(legacy).unwrap();
        match event {
            WingEvent::SyncSession(SessionSnapshot { agent, .. }) => {
                let agent = agent.expect("agent snapshot");
                assert_eq!(
                    agent.provider_name, None,
                    "missing provider_name must deserialize to None"
                );
                assert_eq!(
                    agent.model_display_name, None,
                    "missing model_display_name must deserialize to None"
                );
            }
            _ => panic!("expected SyncSession"),
        }

        // New gateway: provider_name / model_display_name survive a
        // serialize → deserialize round trip.
        let info = AgentInfo {
            model_name: "gpt-4".into(),
            model_id: None,
            system_prompt: None,
            tools: vec![],
            skills: vec![],
            rules: vec![],
            workspace: None,
            provider_name: Some("dashscope-openai".into()),
            model_display_name: Some("DeepSeek-Flash".into()),
        };
        let json = serde_json::to_string(&info).unwrap();
        let back: AgentInfo = serde_json::from_str(&json).unwrap();
        assert_eq!(back.provider_name.as_deref(), Some("dashscope-openai"));
        assert_eq!(back.model_display_name.as_deref(), Some("DeepSeek-Flash"));
    }

    #[test]
    fn deserialize_delivered_event() {
        let json = r#"{
            "type": "delivered",
            "created_at": "2025-01-01T00:00:00",
            "session_id": "abc123",
            "request_id": "req5"
        }"#;
        let event: WingEvent = serde_json::from_str(json).unwrap();
        assert!(matches!(event, WingEvent::Delivered { .. }));
    }

    #[test]
    fn deserialize_error_event_default_status() {
        let json = r#"{
            "type": "error",
            "message": "something broke",
            "created_at": "2025-01-01T00:00:00",
            "session_id": null,
            "request_id": "req6"
        }"#;
        let event: WingEvent = serde_json::from_str(json).unwrap();
        match event {
            WingEvent::Error {
                status_code,
                message,
                ..
            } => {
                assert_eq!(status_code, 500);
                assert_eq!(message, "something broke");
            }
            _ => panic!("expected Error"),
        }
    }

    #[test]
    fn deserialize_diff_content_event() {
        let json = r#"{
            "type": "diff_content",
            "path": "src/main.rs",
            "old_text": "fn old() {}",
            "new_text": "fn new() {}",
            "old_start_line": 42,
            "new_start_line": 43,
            "tool_call_id": "call_edit_1",
            "created_at": "2025-01-01T00:00:00",
            "session_id": "abc",
            "request_id": "req8"
        }"#;
        let event: WingEvent = serde_json::from_str(json).unwrap();
        match event {
            WingEvent::DiffContent {
                path,
                old_text,
                new_text,
                old_start_line,
                new_start_line,
                tool_call_id,
                ..
            } => {
                assert_eq!(path, "src/main.rs");
                assert_eq!(old_text.unwrap(), "fn old() {}");
                assert_eq!(new_text, "fn new() {}");
                assert_eq!(old_start_line, 42);
                assert_eq!(new_start_line, 43);
                assert_eq!(tool_call_id, "call_edit_1");
            }
            _ => panic!("expected DiffContent"),
        }
    }

    #[test]
    fn deserialize_diff_content_window_lines_default_to_one() {
        // Pre-windowing payloads (and old gateways) omit the start lines —
        // the whole file started at line 1, so 1 is the correct default.
        let json = r#"{
            "type": "diff_content",
            "path": "src/main.rs",
            "old_text": "fn old() {}",
            "new_text": "fn new() {}",
            "created_at": "2025-01-01T00:00:00",
            "session_id": "abc",
            "request_id": "req8"
        }"#;
        let event: WingEvent = serde_json::from_str(json).unwrap();
        match event {
            WingEvent::DiffContent {
                old_start_line,
                new_start_line,
                ..
            } => {
                assert_eq!(old_start_line, 1);
                assert_eq!(new_start_line, 1);
            }
            _ => panic!("expected DiffContent"),
        }
    }

    #[test]
    fn deserialize_diff_content_event_tool_call_id_defaults_empty() {
        // Older gateways omit tool_call_id — must default to "" (append fallback).
        let json = r#"{
            "type": "diff_content",
            "path": "src/main.rs",
            "old_text": null,
            "new_text": "fn new() {}",
            "created_at": "2025-01-01T00:00:00",
            "session_id": "abc",
            "request_id": "req8"
        }"#;
        let event: WingEvent = serde_json::from_str(json).unwrap();
        match event {
            WingEvent::DiffContent { tool_call_id, .. } => {
                assert_eq!(tool_call_id, "");
            }
            _ => panic!("expected DiffContent"),
        }
    }

    #[test]
    fn deserialize_context_stats_event() {
        let json = r#"{
            "type": "context_stats",
            "message_count": 10,
            "total_tokens": 5000,
            "context_window_tokens": 80000,
            "created_at": "2025-01-01T00:00:00",
            "session_id": "abc",
            "request_id": "req9"
        }"#;
        let event: WingEvent = serde_json::from_str(json).unwrap();
        match event {
            WingEvent::ContextStats {
                total_tokens,
                context_window_tokens,
                ..
            } => {
                assert_eq!(total_tokens, 5000);
                assert_eq!(context_window_tokens, 80000);
            }
            _ => panic!("expected ContextStats"),
        }
    }

    /// 缓存账本探针的三个可选字段（契约 §5）：带字段的帧可读，缺字段的旧帧照样解码成功。
    #[test]
    fn deserialize_llm_call_metrics_with_and_without_the_cache_fields() {
        let with_cache = r#"{
            "type": "llm_call_metrics",
            "model": "deepseek-v3",
            "prompt_tokens": 14200,
            "completion_tokens": 320,
            "cached_tokens": 0,
            "first_chunk_rt_ms": 210.0,
            "tokens_per_sec": 42.5,
            "cache_expected_tokens": 14200,
            "cache_verdict": "prefix_broken",
            "cache_diverged": "skills:pdf-tools",
            "created_at": "2025-01-01T00:00:00",
            "session_id": "abc123",
            "request_id": "req-metrics"
        }"#;
        let event: WingEvent = serde_json::from_str(with_cache).unwrap();
        match &event {
            WingEvent::LlmCallMetrics {
                cache_expected_tokens,
                cache_verdict,
                cache_diverged,
                cached_tokens,
                ..
            } => {
                assert_eq!(*cache_expected_tokens, Some(14_200));
                assert_eq!(cache_verdict, "prefix_broken");
                assert_eq!(cache_diverged, "skills:pdf-tools");
                assert_eq!(*cached_tokens, 0);
            }
            _ => panic!("expected LlmCallMetrics"),
        }

        // 旧网关：三个键都不发 → 理论水位未知（None）、判定为空串，其余字段照旧可用。
        let legacy = r#"{
            "type": "llm_call_metrics",
            "prompt_tokens": 900,
            "completion_tokens": 12,
            "cached_tokens": 700,
            "first_chunk_rt_ms": 1.0,
            "tokens_per_sec": 2.0,
            "created_at": "2025-01-01T00:00:00",
            "session_id": "abc123",
            "request_id": "req-metrics"
        }"#;
        let event: WingEvent = serde_json::from_str(legacy).unwrap();
        match &event {
            WingEvent::LlmCallMetrics {
                cache_expected_tokens,
                cache_verdict,
                cache_diverged,
                prompt_tokens,
                ..
            } => {
                assert_eq!(*cache_expected_tokens, None);
                assert_eq!(cache_verdict, "");
                assert_eq!(cache_diverged, "");
                assert_eq!(*prompt_tokens, 900);
            }
            _ => panic!("expected LlmCallMetrics"),
        }
        assert_eq!(event.event_type(), "llm_call_metrics");

        // 显式 null（中间代理改写）与缺席同义。
        let nulled = legacy.replace(
            r#""tokens_per_sec": 2.0,"#,
            r#""tokens_per_sec": 2.0, "cache_expected_tokens": null,"#,
        );
        let event: WingEvent = serde_json::from_str(&nulled).unwrap();
        match &event {
            WingEvent::LlmCallMetrics {
                cache_expected_tokens,
                ..
            } => assert_eq!(*cache_expected_tokens, None),
            _ => panic!("expected LlmCallMetrics"),
        }
    }

    #[test]
    fn deserialize_user_message_accepted_event() {
        let json = r#"{
            "type": "user_message_accepted",
            "content": "hello while busy",
            "origin_request_id": "req-42",
            "created_at": "2025-01-01T00:00:00",
            "session_id": "abc123",
            "request_id": "req-turn"
        }"#;
        let event: WingEvent = serde_json::from_str(json).unwrap();
        match &event {
            WingEvent::UserMessageAccepted {
                content,
                origin_request_id,
                ..
            } => {
                assert_eq!(content, "hello while busy");
                assert_eq!(origin_request_id, "req-42");
            }
            _ => panic!("expected UserMessageAccepted"),
        }
        assert_eq!(event.event_type(), "user_message_accepted");
    }

    #[test]
    fn deserialize_tool_call_stream_event() {
        let json = r#"{
            "type": "tool_call_stream",
            "tool_call_id": "tc_stream_1",
            "tool_name": "Bash",
            "args_fragment": "{\"command\": \"ls\"}",
            "is_final": false,
            "created_at": "2025-01-01T00:00:00",
            "session_id": "abc123",
            "request_id": "req10"
        }"#;
        let event: WingEvent = serde_json::from_str(json).unwrap();
        assert_eq!(event.event_type(), "tool_call_stream");
        match event {
            WingEvent::ToolCallStream {
                tool_call_id,
                tool_name,
                args_fragment,
                is_final,
                ..
            } => {
                assert_eq!(tool_call_id, "tc_stream_1");
                assert_eq!(tool_name, "Bash");
                assert_eq!(args_fragment, "{\"command\": \"ls\"}");
                assert!(!is_final);
            }
            _ => panic!("expected ToolCallStream"),
        }
    }

    #[test]
    fn deserialize_tool_call_stream_defaults() {
        let json = r#"{
            "type": "tool_call_stream",
            "tool_call_id": "tc_2",
            "tool_name": "Read",
            "created_at": "2025-01-01T00:00:00",
            "session_id": "abc",
            "request_id": "req11"
        }"#;
        let event: WingEvent = serde_json::from_str(json).unwrap();
        match event {
            WingEvent::ToolCallStream {
                args_fragment,
                is_final,
                ..
            } => {
                assert_eq!(args_fragment, "");
                assert!(!is_final);
            }
            _ => panic!("expected ToolCallStream"),
        }
    }

    // ── tool_call_result 追加字段 tool_media（读图） ─────────────

    #[test]
    fn deserialize_tool_call_result_with_media() {
        let json = r#"{
            "type": "tool_call_result",
            "tool_name": "ReadImage",
            "tool_args": {"path": "/tmp/shot.png"},
            "tool_call_id": "tc_img_1",
            "tool_result": "[image: /tmp/shot.png | png 2880x1800 | 2.4 MB | id 9f3c1a2b | mtime 1789000000]",
            "tool_success": true,
            "tool_media": [
                {"id": "9f3c1a2bde44", "mime": "image/png", "bytes": 123456,
                 "width": 2880, "height": 1800, "name": "shot.png"}
            ],
            "created_at": "2025-01-01T00:00:00",
            "session_id": "abc123",
            "request_id": "req20"
        }"#;
        let event: WingEvent = serde_json::from_str(json).unwrap();
        assert_eq!(event.event_type(), "tool_call_result");
        match event {
            WingEvent::ToolCallResult {
                tool_name,
                tool_media,
                ..
            } => {
                assert_eq!(tool_name, "ReadImage");
                assert_eq!(tool_media.len(), 1);
                let media = &tool_media[0];
                assert_eq!(media.id, "9f3c1a2bde44");
                assert_eq!(media.mime, "image/png");
                assert_eq!(media.bytes, 123456);
                assert_eq!(media.width, 2880);
                assert_eq!(media.height, 1800);
                assert_eq!(media.name.as_deref(), Some("shot.png"));
            }
            _ => panic!("expected ToolCallResult"),
        }
    }

    #[test]
    fn deserialize_tool_call_result_tolerates_missing_or_null_media_fields() {
        // 旧网关：整个 tool_media 键缺席 → 空表，其余字段照旧可用。
        let legacy = r#"{
            "type": "tool_call_result",
            "tool_name": "Bash",
            "tool_args": {},
            "tool_call_id": "tc_old",
            "tool_result": "ok",
            "tool_success": true,
            "created_at": "2025-01-01T00:00:00",
            "session_id": "abc",
            "request_id": "req21"
        }"#;
        match serde_json::from_str::<WingEvent>(legacy).unwrap() {
            WingEvent::ToolCallResult {
                tool_result,
                tool_media,
                ..
            } => {
                assert_eq!(tool_result, "ok");
                assert!(tool_media.is_empty(), "missing key decodes to no media");
            }
            other => panic!("expected ToolCallResult, got {other:?}"),
        }

        // 新网关：name 为 null / 缺席都要容忍（wire 只剥离顶层 null，嵌套 null 原样在线）。
        let null_name = r#"{
            "type": "tool_call_result",
            "tool_name": "ReadImage",
            "tool_args": {},
            "tool_call_id": "tc_img_2",
            "tool_result": "…",
            "tool_success": true,
            "tool_media": [
                {"id": "aa", "mime": "image/gif", "bytes": 7,
                 "width": 1, "height": 2, "name": null},
                {"id": "bb", "mime": "image/webp", "bytes": 8,
                 "width": 3, "height": 4}
            ],
            "created_at": "2025-01-01T00:00:00",
            "session_id": "abc",
            "request_id": "req22"
        }"#;
        match serde_json::from_str::<WingEvent>(null_name).unwrap() {
            WingEvent::ToolCallResult { tool_media, .. } => {
                assert_eq!(tool_media.len(), 2);
                assert_eq!(tool_media[0].name, None, "explicit null degrades to None");
                assert_eq!(tool_media[1].name, None, "absent key degrades to None");
                assert_eq!(tool_media[1].mime, "image/webp");
            }
            other => panic!("expected ToolCallResult, got {other:?}"),
        }
    }

    /// `tool_media: null` / 非数组形状 → 空表；整帧照常解析。
    #[test]
    fn deserialize_tool_media_null_and_non_array_decode_as_empty() {
        for media in ["null", "42", "{}", r#""nope""#] {
            let json = format!(
                r#"{{
                    "type": "tool_call_result",
                    "tool_name": "ReadImage",
                    "tool_args": {{}},
                    "tool_call_id": "tc_img_3",
                    "tool_result": "…",
                    "tool_success": true,
                    "tool_media": {media},
                    "created_at": "2025-01-01T00:00:00",
                    "session_id": "abc",
                    "request_id": "req23"
                }}"#
            );
            match serde_json::from_str::<WingEvent>(&json).unwrap() {
                WingEvent::ToolCallResult { tool_media, .. } => {
                    assert!(tool_media.is_empty(), "tool_media={media}");
                }
                other => panic!("expected ToolCallResult, got {other:?}"),
            }
        }
    }

    /// 单条畸形只跳过该条：合法条目与整帧都必须保留。
    #[test]
    fn deserialize_tool_media_skips_only_malformed_entries() {
        let json = r#"{
            "type": "tool_call_result",
            "tool_name": "ReadImage",
            "tool_args": {},
            "tool_call_id": "tc_img_4",
            "tool_result": "[image: ok]",
            "tool_success": true,
            "tool_media": [
                {"id": "good", "mime": "image/png", "bytes": 10,
                 "width": 20, "height": 30, "name": "ok.png"},
                {"id": "no-width", "mime": "image/png", "bytes": 1, "height": 3},
                {"id": "bytes-str", "mime": "image/png", "bytes": "1",
                 "width": 2, "height": 3},
                {"id": "width-overflow", "mime": "image/png", "bytes": 1,
                 "width": 4294967296, "height": 3},
                7,
                {"id": "last", "mime": "image/gif", "bytes": 5,
                 "width": 6, "height": 7, "name": null}
            ],
            "created_at": "2025-01-01T00:00:00",
            "session_id": "abc",
            "request_id": "req24"
        }"#;
        match serde_json::from_str::<WingEvent>(json).unwrap() {
            WingEvent::ToolCallResult {
                tool_result,
                tool_media,
                ..
            } => {
                assert_eq!(tool_result, "[image: ok]", "结果行不能被吞掉");
                assert_eq!(tool_media.len(), 2, "只保留两条合法条目");
                assert_eq!(tool_media[0].id, "good");
                assert_eq!(tool_media[0].name.as_deref(), Some("ok.png"));
                assert_eq!(tool_media[1].id, "last");
                assert_eq!(tool_media[1].name, None);
            }
            other => panic!("expected ToolCallResult, got {other:?}"),
        }
    }

    // ── Wire frames after null/storage-field stripping (lean-event-log) ──
    //
    // The backend `wire_dump` strips storage-only fields (role / parent_uuid /
    // unzip_last_uuid / target / persist) and every null-valued field. These
    // lock that the Rust mirror still parses such frames — missing `Option<T>`
    // fields fall back to None, and SyncSession's replay materials default.

    #[test]
    fn deserialize_stripped_text_frame() {
        // No session_id (global / stripped null), no role/parent_uuid/persist.
        let json = r#"{
            "type": "text",
            "content": "hello",
            "created_at": "2025-01-01T00:00:00",
            "request_id": "req1"
        }"#;
        let event: WingEvent = serde_json::from_str(json).unwrap();
        match event {
            WingEvent::Text { content, meta } => {
                assert_eq!(content, "hello");
                assert!(meta.session_id.is_none(), "absent session_id → None");
            }
            _ => panic!("expected Text"),
        }
    }

    #[test]
    fn deserialize_stripped_diff_frame_missing_old_text() {
        // old_text=None (new file) is stripped → must parse as None.
        let json = r#"{
            "type": "diff_content",
            "path": "new.txt",
            "new_text": "content",
            "created_at": "2025-01-01T00:00:00",
            "session_id": "s1",
            "request_id": "req2"
        }"#;
        let event: WingEvent = serde_json::from_str(json).unwrap();
        match event {
            WingEvent::DiffContent {
                path,
                old_text,
                new_text,
                tool_call_id,
                ..
            } => {
                assert_eq!(path, "new.txt");
                assert!(old_text.is_none(), "absent old_text → None (new file)");
                assert_eq!(new_text, "content");
                assert_eq!(tool_call_id, "", "absent tool_call_id → default empty");
            }
            _ => panic!("expected DiffContent"),
        }
    }

    #[test]
    fn deserialize_stripped_error_frame() {
        // error_code / detail are None → stripped → must parse as None.
        let json = r#"{
            "type": "error",
            "message": "boom",
            "status_code": 500,
            "created_at": "2025-01-01T00:00:00",
            "request_id": "req3"
        }"#;
        let event: WingEvent = serde_json::from_str(json).unwrap();
        match event {
            WingEvent::Error {
                message,
                error_code,
                detail,
                ..
            } => {
                assert_eq!(message, "boom");
                assert!(error_code.is_none());
                assert!(detail.is_none());
            }
            _ => panic!("expected Error"),
        }
    }

    #[test]
    fn deserialize_sync_session_with_all_replay_materials_defaulted() {
        // The replay materials are all optional within one version: a frame
        // carrying only committed messages (nothing in flight, nothing
        // anchored) parses and degrades to "replay committed only". `status` is
        // not part of that tolerance — it is required (see
        // `sync_session_status_is_required_and_strict`).
        let json = r#"{
            "type": "sync_session",
            "session_id": "s1",
            "status": "idle",
            "messages": [{"role": "user", "content": "hi"}],
            "created_at": "2025-01-01T00:00:00",
            "request_id": "req4"
        }"#;
        let event: WingEvent = serde_json::from_str(json).unwrap();
        match event {
            WingEvent::SyncSession(SessionSnapshot {
                session_id,
                messages,
                uncommitted,
                uncommitted_tools,
                events,
                turn_started_at,
                tool_execution_timings,
                ..
            }) => {
                assert!(tool_execution_timings.is_empty());
                assert_eq!(session_id, "s1");
                assert_eq!(messages.len(), 1);
                assert!(uncommitted.is_none());
                assert!(uncommitted_tools.is_empty());
                assert!(events.is_empty());
                assert!(turn_started_at.is_none());
            }
            _ => panic!("expected SyncSession"),
        }
    }

    #[test]
    fn sync_session_reports_its_own_session_id() {
        // `SyncSession` carries `session_id` as a **named** field: serde's
        // flatten only sees the leftover keys, so the flattened meta never
        // holds this id. `session_id()` must read the named field — frontends
        // route the replay snapshot by it (wing acp's `SessionHub::dispatch`).
        let json = r#"{
            "type": "sync_session",
            "session_id": "s1",
            "status": "idle",
            "created_at": "2025-01-01T00:00:00",
            "request_id": "req4"
        }"#;
        let event: WingEvent = serde_json::from_str(json).unwrap();
        assert_eq!(event.session_id(), Some("s1"));

        // 缺 key → 与 meta 口径一致：None（不是空串）。
        let bare = r#"{
            "type": "sync_session",
            "status": "idle",
            "created_at": "2025-01-01T00:00:00",
            "request_id": "req4"
        }"#;
        let event: WingEvent = serde_json::from_str(bare).unwrap();
        assert_eq!(event.session_id(), None);
    }

    #[test]
    fn session_status_list_spellings_match_snapshot_serialization() {
        for status in [
            SessionStatus::Inactive,
            SessionStatus::Idle,
            SessionStatus::Working,
            SessionStatus::Waiting,
        ] {
            assert_eq!(SessionStatus::parse(status.as_str()), Some(status));
            assert_eq!(serde_json::to_value(status).unwrap(), status.as_str());
        }
    }

    #[test]
    fn deserialize_sync_session_status() {
        // The working-state carrier: every status decodes to its variant and
        // answers `turn_in_flight` (working / waiting are a turn in flight).
        for (raw, expected, in_flight) in [
            ("idle", SessionStatus::Idle, false),
            ("inactive", SessionStatus::Inactive, false),
            ("working", SessionStatus::Working, true),
            ("waiting", SessionStatus::Waiting, true),
        ] {
            let json = format!(
                r#"{{"type": "sync_session", "session_id": "s1", "status": "{raw}",
                     "created_at": "2026-01-01T00:00:00", "request_id": "req"}}"#
            );
            let event: WingEvent = serde_json::from_str(&json).unwrap();
            match event {
                WingEvent::SyncSession(SessionSnapshot { status, .. }) => {
                    assert_eq!(status, expected, "raw {raw:?}");
                    assert_eq!(status.turn_in_flight(), in_flight);
                }
                _ => panic!("expected SyncSession"),
            }
        }

        // The list endpoint's string vocabulary parses through `parse` (that
        // surface is display-only, so an unknown value is the caller's call).
        assert_eq!(
            SessionStatus::parse("working"),
            Some(SessionStatus::Working)
        );
        assert_eq!(SessionStatus::parse("compacting"), None);
    }

    #[test]
    fn sync_session_status_is_required_and_strict() {
        // The snapshot must *state* the turn state: a payload without the field,
        // or with a value this build does not know, is a protocol error (CLI and
        // gateway ship as one version) — it must not silently decode to "idle",
        // which is exactly the inference this field exists to remove.
        let missing = r#"{
            "type": "sync_session",
            "session_id": "s1",
            "messages": [],
            "created_at": "2026-01-01T00:00:00",
            "request_id": "req"
        }"#;
        assert!(
            serde_json::from_str::<WingEvent>(missing).is_err(),
            "a sync_session without status must fail to decode"
        );

        let unknown = missing.replace(
            "\"messages\": []",
            "\"messages\": [], \"status\": \"compacting\"",
        );
        assert!(
            serde_json::from_str::<WingEvent>(&unknown).is_err(),
            "an unknown status must fail to decode"
        );
    }

    #[test]
    fn deserialize_sync_session_with_uncommitted() {
        let json = r#"{
            "type": "sync_session",
            "session_id": "s1",
            "messages": [],
            "uncommitted": {"role": "assistant", "content": "partial", "tool_calls": [
                {"id": "tc2", "name": "Bash", "arguments": {"command": "ls"}}
            ]},
            "tool_execution_timings": {"tc2": {"elapsed_ms": 1000, "running": true, "timeout_secs": 30}},
            "uncommitted_tools": [
                {"tool_call_id": "tc1", "tool_name": "Bash", "args_fragment": "{\"c"}
            ],
            "events": [{"type": "diff_content", "path": "f", "new_text": "x"}],
            "status": "working",
            "turn_started_at": "2026-01-01T00:00:00+00:00",
            "created_at": "2026-01-01T00:00:00+00:00",
            "request_id": "req5"
        }"#;
        let event: WingEvent = serde_json::from_str(json).unwrap();
        match event {
            WingEvent::SyncSession(SessionSnapshot {
                uncommitted,
                uncommitted_tools,
                turn_started_at,
                tool_execution_timings,
                ..
            }) => {
                assert_eq!(tool_execution_timings["tc2"].elapsed_ms, 1000);
                assert!(tool_execution_timings["tc2"].running);
                assert!(uncommitted.is_some());
                assert_eq!(uncommitted_tools.len(), 1);
                assert_eq!(uncommitted_tools[0]["tool_call_id"].as_str(), Some("tc1"));
                assert_eq!(
                    turn_started_at.as_deref(),
                    Some("2026-01-01T00:00:00+00:00")
                );
            }
            _ => panic!("expected SyncSession"),
        }
    }

    #[test]
    fn deserialize_ask_event_with_panel_questions() {
        // Wire contract with the Python AskUserQuestion tool
        // (AskQuestion.model_dump(by_alias=True)): header + multiSelect +
        // options[{label, description}].
        let json = r#"{
            "type": "ask",
            "tool_call_id": "tc_ask",
            "questions": [
                {
                    "id": "features",
                    "header": "测试项",
                    "question": "测哪些？",
                    "multiSelect": true,
                    "options": [
                        {"label": "多选交互", "description": "测试 multiSelect"},
                        {"label": "代码预览", "description": ""}
                    ]
                }
            ],
            "created_at": "2026-01-01T00:00:00+00:00",
            "request_id": "req6"
        }"#;
        let event: WingEvent = serde_json::from_str(json).unwrap();
        match event {
            WingEvent::Ask { questions, .. } => {
                let q = &questions[0];
                assert_eq!(q.id, "features");
                assert_eq!(q.header, "测试项");
                assert!(q.multi_select);
                assert_eq!(q.tab_label(), "测试项");
                assert_eq!(q.options.len(), 2);
                assert_eq!(q.options[0].label, "多选交互");
                assert_eq!(q.options[0].description, "测试 multiSelect");
                assert_eq!(q.options[1].description, "");
            }
            _ => panic!("expected Ask"),
        }
    }

    #[test]
    fn deserialize_legacy_ask_question_falls_back_to_choices() {
        // Old gateway records carry plain-string choices and no header —
        // serde defaults must keep them parseable; AskPanel normalizes them.
        let json = r#"{
            "type": "ask",
            "tool_call_id": "tc_old",
            "questions": [{"id": "q1", "question": "proceed?", "choices": ["y", "n"]}],
            "created_at": "2026-01-01T00:00:00+00:00",
            "request_id": "req7"
        }"#;
        let event: WingEvent = serde_json::from_str(json).unwrap();
        match event {
            WingEvent::Ask { questions, .. } => {
                let q = &questions[0];
                assert!(!q.multi_select);
                assert!(q.options.is_empty());
                assert_eq!(q.choices, vec!["y".to_string(), "n".to_string()]);
                assert_eq!(q.tab_label(), "q1", "missing header falls back to id");
            }
            _ => panic!("expected Ask"),
        }
    }

    // ── from_history_value: chain-record decode (replay) ─────────────

    #[test]
    fn history_value_decodes_payload_without_meta() {
        // Chain records from `wire_dump` always carry meta, but replay never
        // reads it — payload-only records (hand-written fixtures) must decode.
        let value = serde_json::json!({
            "type": "diff_content",
            "path": "main.rs",
            "old_text": null,
            "new_text": "fn main() {}",
            "tool_call_id": "tc-1",
        });
        match WingEvent::from_history_value(&value).unwrap() {
            WingEvent::DiffContent { path, new_text, .. } => {
                assert_eq!(path, "main.rs");
                assert_eq!(new_text, "fn main() {}");
            }
            other => panic!("expected DiffContent, got {other:?}"),
        }
    }

    #[test]
    fn history_value_backfills_null_meta() {
        // Explicit null meta degrades the same way as a missing key.
        let value = serde_json::json!({
            "type": "ask",
            "tool_call_id": "ask-1",
            "created_at": null,
            "request_id": null,
        });
        let event = WingEvent::from_history_value(&value).unwrap();
        assert_eq!(event.event_type(), "ask");
        assert_eq!(event.request_id(), Some(""));
    }

    #[test]
    fn history_facts_with_wire_metadata_decode_without_tool_call_id() {
        for mut payload in [
            serde_json::json!({"type": "interrupted", "dropped_request_ids": ["queued"]}),
            serde_json::json!({
                "type": "error", "message": "busy", "status_code": 409,
                "error_code": "turn_busy", "detail": "try again"
            }),
            serde_json::json!({
                "type": "compact_done", "original_tokens": 180,
                "compressed_tokens": 42, "model": "model-a"
            }),
        ] {
            payload["created_at"] = "2026-01-01T00:00:00Z".into();
            payload["request_id"] = "request-1".into();
            payload["session_id"] = "session-1".into();
            let event = WingEvent::from_history_value(&payload).unwrap();
            assert_eq!(event.event_type(), payload["type"].as_str().unwrap());
            assert_eq!(serde_json::to_value(event).unwrap(), payload);
        }
    }

    #[test]
    fn history_value_null_tool_call_id_reads_as_absent() {
        // The renderers treat null `tool_call_id` exactly like an absent one
        // (the replaced decoders declared it `Option<String>`): both decode to
        // "" — diff renders with the append fallback, ask keeps an empty id.
        for event_type in ["diff_content", "ask"] {
            let mut payload = serde_json::json!({
                "type": event_type,
                "tool_call_id": null,
                "created_at": "2026-01-01T00:00:00Z",
                "request_id": "request-1",
                "session_id": "session-1",
            });
            if event_type == "diff_content" {
                payload["path"] = "f".into();
                payload["new_text"] = "n".into();
            }
            assert!(WingEvent::deserialize(&payload).is_err(), "{event_type}");
            let from_null = WingEvent::from_history_value(&payload).unwrap();
            payload.as_object_mut().unwrap().remove("tool_call_id");
            let live = WingEvent::deserialize(&payload).unwrap();
            let from_absent = WingEvent::from_history_value(&payload).unwrap();
            let expected = serde_json::to_value(live).unwrap();
            for event in [&from_absent, &from_null] {
                assert_eq!(
                    serde_json::to_value(event).unwrap(),
                    expected,
                    "{event_type}"
                );
                assert_eq!(event.request_id(), Some("request-1"));
                assert_eq!(event.session_id(), Some("session-1"));
            }

            let id = |ev: &WingEvent| match ev {
                WingEvent::DiffContent { tool_call_id, .. }
                | WingEvent::Ask { tool_call_id, .. } => tool_call_id.clone(),
                other => panic!("expected diff/ask, got {other:?}"),
            };
            assert_eq!(id(&from_null), "");
            assert_eq!(id(&from_absent), "");
            assert_eq!(id(&from_null), id(&from_absent), "{event_type}");
        }
    }

    #[test]
    fn history_value_unknown_type_is_unknown() {
        let value = serde_json::json!({"type": "from_the_future", "anything": true});
        assert!(matches!(
            WingEvent::from_history_value(&value).unwrap(),
            WingEvent::Unknown
        ));
    }

    #[test]
    fn history_value_malformed_payloads_fail() {
        // Known type missing a required payload field → error (caller skips).
        assert!(
            WingEvent::from_history_value(&serde_json::json!({
                "type": "diff_content",
                "path": "f",
            }))
            .is_err()
        );
        let malformed_fact = serde_json::json!({
            "type": "compact_done", "original_tokens": 180,
            "created_at": "2026-01-01T00:00:00Z",
            "request_id": "request-1", "session_id": "session-1",
        });
        assert_eq!(
            WingEvent::from_history_value(&malformed_fact)
                .unwrap_err()
                .to_string(),
            "missing field `compressed_tokens`"
        );
        // No discriminator at all.
        assert!(WingEvent::from_history_value(&serde_json::json!({})).is_err());
        assert!(WingEvent::from_history_value(&serde_json::json!({"type": 5})).is_err());
    }

    /// `settings_changed`：全字段解码，且**缺字段也能解码**
    /// （旧网关 / 全局事件不带 session_id）——面板只按指纹比对。
    #[test]
    fn deserialize_settings_changed_event() {
        let json = r#"{
            "type": "settings_changed",
            "changed": ["gateway.port", "colors.accent"],
            "restart_required": ["gateway.port"],
            "setup_mode_exited": true,
            "fingerprint": "fnv1a64:0123456789abcdef",
            "created_at": "2026-01-01T00:00:00",
            "request_id": "req-settings"
        }"#;
        let event: WingEvent = serde_json::from_str(json).unwrap();
        match &event {
            WingEvent::SettingsChanged {
                changed,
                restart_required,
                setup_mode_exited,
                fingerprint,
                ..
            } => {
                assert_eq!(changed, &["gateway.port", "colors.accent"]);
                assert_eq!(restart_required, &["gateway.port"]);
                assert!(setup_mode_exited);
                assert_eq!(fingerprint, "fnv1a64:0123456789abcdef");
            }
            other => panic!("expected SettingsChanged, got {other:?}"),
        }
        assert_eq!(event.event_type(), "settings_changed");
        // 全局事件：没有 session_id —— 事件路由不按会话过滤它（`session_id()` 为 None）。
        assert_eq!(event.session_id(), None);
    }
}
