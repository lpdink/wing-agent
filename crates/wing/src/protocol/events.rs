//! WingEvent enum and all associated types.
//!
//! The Go gateway registers event fields in `gateway/internal/conversation/event.go`.
//! `TestWSWireFixtures` checks the frames consumed by the Rust wire tests.

use std::collections::HashMap;

use serde::Deserialize;
use serde::Serialize;

use super::MessageSender;
use super::media::tool_media_refs;
use wing_api_client::models::{MediaRef, SessionListDelta};
use wing_api_client::models::{SessionUsage, WsToolCallRequest};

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
    /// Local naive ISO-8601 timestamp string (no offset; the gateway stamps
    /// `datetime.now()`). Carried opaquely — the client never parses it.
    pub created_at: String,
    /// Session this event belongs to. `#[serde(default)]` makes the tolerance
    /// explicit: the wire serializer strips null fields, so global events (no
    /// session) arrive without this key — serde already maps a missing
    /// `Option<T>` to `None`, this documents the intent.
    ///
    /// `skip_serializing_if` is load-bearing, not cosmetic: `EventMeta` is
    /// `#[serde(flatten)]`-ed into every event that carries event metadata, and
    /// a snapshot ([`SessionSnapshot`]) carries its own **named** `session_id`.
    /// serde's flatten only sees the leftover keys, so on a snapshot this field
    /// decodes to `None` — writing it back as `null` would land on the same
    /// JSON key *after* the named field and overwrite the real id. Skipping the
    /// `None` also matches `wire_dump`'s top-level null stripping (the wire
    /// never carries `"session_id": null`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    /// Unique request correlation id.
    pub request_id: String,
}

/// Session runtime status in snapshots and list rows.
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

/// How an ask round ended, as reported by `ask_settled`.
///
/// There is no `pending` value: **`pending` is the `ask` event itself**
/// ([`WingEvent::Ask`]), so "an open round" and "a settled round" are two types
/// rather than one type with a flag. A settlement is written once per ask round,
/// next to the `ask` it settles (same `tool_call_id`, same `questions`, plus the
/// authoritative `answer`); frontends render the finished card from it alone and
/// never correlate a tool call / tool result to reconstruct what was asked.
///
/// Strict on purpose (same discipline as [`SessionStatus`]): CLI and gateway
/// ship as one version, so an unknown state is a version mismatch and fails the
/// decode instead of guessing what the card means.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AskEndState {
    /// The user answered (for a Bash confirmation: answered with something we
    /// could not parse — the round is over either way).
    Answered,
    /// The user cancelled (the `session.AskCancelToken` sentinel).
    Cancelled,
    /// The feedback deadline expired.
    Expired,
    /// The turn was interrupted / the waiter was dropped.
    Interrupted,
}

/// A user input queued in the inbox, as broadcast and projected by snapshots.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QueuedUserMessage {
    pub origin_request_id: String,
    pub content: String,
    #[serde(default, deserialize_with = "super::media::user_media_refs")]
    pub media: Vec<MediaRef>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sender: Option<MessageSender>,
    /// The source session, if known.
    #[serde(default)]
    pub origin_session_id: Option<String>,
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
    /// Ordered, uncommitted user inputs (empty = nothing queued).
    ///
    /// Required: the latest gateway always states the queue, so a frontend
    /// settles its local echoes from this list and never from a presence flag.
    pub pending_user_messages: Vec<QueuedUserMessage>,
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
    /// 无跨通道定序，不能拿来做基线）。缺省 → None（按零基线）。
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
    ///
    /// `session.Session.Post` validates the input and checks session state before
    /// emitting `delivered`. Admission failures yield only `error` for that request.
    /// Metadata and history writes can still fail after delivery.
    #[serde(rename = "delivered")]
    Delivered {
        #[serde(flatten)]
        meta: EventMeta,
    },

    /// One-shot notice (retry in progress, degradation, …).
    ///
    /// The TUI renders `notice` as a system message and keeps the turn running,
    /// even at level `error`. The gateway broadcasts it without saving it to history.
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
        /// 工具产生的媒体引用（如 Read 返回的图片）。键必填（空表 = 没有媒体）；
        /// 条目级宽容：一条坏引用只跳过该条，整帧结果照常解码。
        #[serde(deserialize_with = "tool_media_refs")]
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
        /// 理论可命中 token（缓存账本探针；无参照 → None）。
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

    /// Agent asks the user a question — the **open** half of an ask round.
    ///
    /// One shape only: `questions[]` (the `AskUserQuestion` wire shape). The
    /// retired single-question `question`/`choices`/`required` form is gone —
    /// a Bash dangerous-command confirmation arrives as one single-select
    /// question like every other ask.
    ///
    /// **One ask round is two records of two types**: this one (the question was
    /// asked, the waiter is open) and, when the round ends, [`WingEvent::AskSettled`].
    /// Both share `tool_call_id`; the settlement repeats `questions` so it is
    /// self-contained. The settlement is a separate type on purpose: `ask` keeps
    /// the shape it has always had, and "open" vs "settled" is not a field any
    /// producer can get wrong.
    #[serde(rename = "ask")]
    Ask {
        /// Correlation id — echo back via send_message to resolve this ask's
        /// feedback waiter (distinguishes replies under concurrent asks).
        /// Required on the wire (the backend always injects one); an empty value
        /// cannot be routed to a waiter, so every frontend treats it as
        /// unanswerable.
        tool_call_id: String,
        /// Required: the ask always states its questions. An empty list is a
        /// producer bug — the frontends answer it cancelled rather than sending
        /// an empty reply (an invalid option) or leaving the turn to the
        /// feedback timeout.
        questions: Vec<AskQuestion>,
        #[serde(flatten)]
        meta: EventMeta,
    },

    /// How an ask round ended — the **settled** half of the pair.
    ///
    /// Self-contained: repeats the questions, so a frontend renders the finished
    /// record from this event alone (`state` + `answer` + `questions`).
    #[serde(rename = "ask_settled")]
    AskSettled {
        /// The id of the `ask` this settles (one settlement per round; a Bash
        /// confirmation that re-asks reuses the id, so pairing walks the chain).
        tool_call_id: String,
        /// The questions this round asked (the record renders on its own).
        questions: Vec<AskQuestion>,
        /// How it ended. Required and strict: there is no `pending` value —
        /// `pending` *is* the `ask` event.
        state: AskEndState,
        /// The user's reply, verbatim (possibly still carrying the panel's
        /// `header: ` prefix). Only `answered` carries one: the cancel sentinel
        /// is internal and never leaks here, so absent = no reply.
        answer: Option<String>,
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

    /// Per-request acceptance: settles the client's local echo and feeds usage
    /// accounting.
    #[serde(rename = "user_message_accepted")]
    UserMessageAccepted {
        content: String,
        origin_request_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        sender: Option<MessageSender>,
        /// The source session of this input (independent of the batch merge).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        origin_session_id: Option<String>,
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
        #[serde(default, skip_serializing_if = "Option::is_none")]
        sender: Option<MessageSender>,
        /// The source session, if shared by all inputs in the batch.
        #[serde(default)]
        origin_session_id: Option<String>,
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
    /// execution. An id no cell carries (a lost ToolCall event) falls back to
    /// append.
    ///
    /// The payload is a **window**: `old_text` / `new_text` carry the changed
    /// region ± context lines (Edit), or the full content (Write /
    /// new files). `old_start_line` / `new_start_line` are the 1-based
    /// absolute line numbers of the window's first line in the old / new
    /// revision — the TUI renders the given rows verbatim and uses these for
    /// the gutter and the `@@` header. Required: the gateway always windows.
    #[serde(rename = "diff_content")]
    DiffContent {
        path: String,
        old_text: Option<String>,
        new_text: String,
        old_start_line: usize,
        new_start_line: usize,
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
    /// 字段一律 `#[serde(default)]`：每一段都有「这次保存没碰它」的含义（本变体只在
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
        /// inbox (queue order). Exactly those are settled as discarded, so
        /// messages that arrived while the interrupt was in flight stay
        /// pending.
        dropped_request_ids: Vec<String>,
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

    // ---- aside ----
    // 四个事件都 `persist=False`：只广播、永不重放（不进 history / `get_active_events`），客户端按自己发起
    // 的 `request_id` 认领。`aside_started` 不带用户原文（隐私面）。
    /// 旁路调用被受理：其它订阅者据此知道「有个旁路在跑」。
    #[serde(rename = "aside_started")]
    AsideStarted {
        /// 旁路的消费者（`btw` / `dream`）；空串 = 未声明。
        #[serde(default)]
        purpose: String,
        #[serde(flatten)]
        meta: EventMeta,
    },

    /// 旁路的流式增量：`kind` 说明这一段是正文还是思考。
    ///
    /// `Reasoning` 让等待答案的卡片有东西可显示（最近两行思考）：两条流在不同时刻到达，
    /// 客户端按 `kind` 分流。两条流的权威副本都在 [`WingEvent::AsideDone`]。
    ///
    /// `kind` **必填且封闭**：未知 / 空值一律解码失败——版本不一致要在解码处炸，
    /// 而不是把思考静默画进正文。
    #[serde(rename = "aside_delta")]
    AsideDelta {
        #[serde(default)]
        purpose: String,
        kind: AsideDeltaKind,
        content: String,
        #[serde(flatten)]
        meta: EventMeta,
    },

    /// 旁路终局：正文的权威副本 + 用量 + 被丢弃的工具调用 + 缓存归因。
    #[serde(rename = "aside_done")]
    AsideDone {
        #[serde(default)]
        purpose: String,
        /// 答案全文（权威副本：客户端漏帧 / 断流时以它为准）。
        #[serde(default)]
        content: String,
        #[serde(default)]
        reasoning_content: Option<String>,
        #[serde(default)]
        stop_reason: Option<String>,
        #[serde(default)]
        prompt_tokens: i64,
        #[serde(default)]
        completion_tokens: i64,
        #[serde(default)]
        cached_tokens: i64,
        /// 模型试图调用、被丢弃的工具名（旁路永不执行工具）。
        #[serde(default)]
        tools_ignored: Vec<String>,
        /// 理论可命中 token（缓存账本探针；无参照 → None）。
        #[serde(default)]
        cache_expected_tokens: Option<i64>,
        /// 缓存判定词表（空串 = 未记账 / 探针关闭）。
        #[serde(default)]
        cache_verdict: String,
        #[serde(default)]
        duration_ms: i64,
        #[serde(default)]
        model: String,
        #[serde(flatten)]
        meta: EventMeta,
    },

    /// 旁路失败（空响应 / 上游错误 / 被 interrupt 取消）——绝不给静默空答案。
    #[serde(rename = "aside_failed")]
    AsideFailed {
        #[serde(default)]
        purpose: String,
        #[serde(default)]
        message: String,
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
        #[serde(skip_serializing_if = "Option::is_none")]
        interrupted: Option<bool>,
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

    /// Private host RPCs bypass session subscriptions, including the live event projector.
    #[serde(rename = "tool_call_request")]
    ToolCallRequest {
        call_id: String,
        name: String,
        arguments: serde_json::Value,
        #[serde(skip_serializing_if = "Option::is_none")]
        session_id: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        request_id: Option<String>,
    },
    #[serde(rename = "tool_call_cancel")]
    ToolCallCancel { call_id: String },

    /// Catch-all for unknown event types — prevents deserialization failures
    /// when wing adds new event types.
    #[serde(other)]
    Unknown,
}

/// `aside_delta.kind` 的通道：正文或思考。
///
/// 封闭词表（`snake_case` 线格式）：未知值解码失败——把思考静默画进正文比一条报错难查
/// 得多。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AsideDeltaKind {
    /// 答案正文（卡片加到 `answer`）。
    Text,
    /// 思考增量（卡片加到 `thinking`，等待态显示最近两行）。
    Reasoning,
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
    /// Warnings for headless clients. Retry progress can contain upstream diagnostics.
    pub(crate) fn non_retry_warning(&self) -> Option<&str> {
        match self {
            Self::Notice {
                level,
                message,
                attempt: None,
                max_attempts: None,
                retry_in_s: None,
                ..
            } if level.eq_ignore_ascii_case("warning") && !message.trim().is_empty() => {
                Some(message)
            }
            _ => None,
        }
    }

    /// Decode a complete frame before serde's internally tagged enum buffers
    /// free-form numbers. Invalid events must reach the transport's close reason.
    pub(crate) fn decode_wire(text: &str) -> Result<Self, String> {
        // Reading just the tag skips even numbers outside f64 range. Never log
        // the frame or serde's error text, which can contain argument values.
        #[derive(Deserialize)]
        struct Tag {
            #[serde(rename = "type")]
            kind: String,
        }
        let Ok(Tag { kind }) = serde_json::from_str(text) else {
            return Err(format!(
                "gateway payload is not a valid event ({} bytes)",
                text.len()
            ));
        };
        // The display decoder buffers numbers in an internally tagged enum. Host calls
        // must validate the original bytes, including frames released after reassembly.
        if kind == "tool_call_request" {
            return Self::decode_tool_call(text);
        }
        if let Ok(event) = wing_api_client::session_json::decode_event::<WingEvent>(text) {
            return Ok(event);
        }
        if matches!(kind.as_str(), "session_list_changed" | "session_list_reset") {
            #[derive(Deserialize)]
            struct Generation {
                generation: u64,
            }
            let generation = serde_json::from_str::<Generation>(text)
                .ok()
                .map(|g| g.generation);
            return Ok(Self::SessionListReset { generation });
        }

        // Ask the same enum about the discriminator alone. Future events may
        // have opaque payloads that serde cannot buffer as JSON numbers.
        let tag = serde::de::value::MapDeserializer::<_, serde_json::Error>::new(std::iter::once(
            ("type", kind.as_str()),
        ));
        if matches!(Self::deserialize(tag), Ok(Self::Unknown)) {
            return Ok(Self::Unknown);
        }
        Err(format!(
            "{kind} is not a valid event ({} bytes)",
            text.len()
        ))
    }

    fn decode_tool_call(text: &str) -> Result<Self, String> {
        if let Ok(call) = serde_json::from_str::<WsToolCallRequest>(text) {
            return Ok(Self::ToolCallRequest {
                call_id: call.call_id,
                name: call.name,
                arguments: call.arguments,
                session_id: call.session_id,
                request_id: call.request_id,
            });
        }
        // Recover only the route of a rejected request. A null argument cannot reach approval.
        #[derive(Deserialize)]
        struct Route {
            call_id: String,
            name: String,
            session_id: Option<String>,
            request_id: Option<String>,
        }
        let route: Route = serde_json::from_str(text).map_err(|_| "invalid tool call route")?;
        Ok(Self::ToolCallRequest {
            call_id: route.call_id,
            name: route.name,
            arguments: serde_json::Value::Null,
            session_id: route.session_id,
            request_id: route.request_id,
        })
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
            Self::AskSettled { .. } => "ask_settled",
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
            Self::AsideStarted { .. } => "aside_started",
            Self::AsideDelta { .. } => "aside_delta",
            Self::AsideDone { .. } => "aside_done",
            Self::AsideFailed { .. } => "aside_failed",
            Self::ContextStats { .. } => "context_stats",
            Self::BranchTargets { .. } => "branch_targets",
            Self::AssistantTurn { .. } => "assistant_turn",
            Self::ToolResultTurn { .. } => "tool_result_turn",
            Self::TurnResult { .. } => "turn_result",
            Self::SessionInit { .. } => "session_init",
            Self::SessionListChanged(_) => "session_list_changed",
            Self::SessionListReset { .. } => "session_list_reset",
            Self::ToolCallRequest { .. } => "tool_call_request",
            Self::ToolCallCancel { .. } => "tool_call_cancel",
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
            | Self::AskSettled { meta, .. }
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
            | Self::AsideStarted { meta, .. }
            | Self::AsideDelta { meta, .. }
            | Self::AsideDone { meta, .. }
            | Self::AsideFailed { meta, .. }
            | Self::ContextStats { meta, .. }
            | Self::BranchTargets { meta, .. }
            | Self::AssistantTurn { meta, .. }
            | Self::ToolResultTurn { meta, .. }
            | Self::TurnResult { meta, .. }
            | Self::SessionInit { meta, .. } => Some(meta),
            Self::SyncSession(snapshot) | Self::SessionHistoryRefreshed(snapshot) => {
                Some(&snapshot.meta)
            }
            Self::ToolCallRequest { .. }
            | Self::ToolCallCancel { .. }
            | Self::SessionListChanged(_)
            | Self::SessionListReset { .. }
            | Self::Unknown => None,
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
        // The drop list is required: exactly the listed request ids were
        // discarded from the agent inbox.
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
            } => assert_eq!(dropped_request_ids, vec!["req-a", "req-b"]),
            _ => panic!("expected Interrupted"),
        }

        // A frame without the field is a protocol error, not "drop everything".
        let missing = r#"{
            "type": "interrupted",
            "created_at": "2025-01-01T00:00:00",
            "session_id": "abc123",
            "request_id": "req5"
        }"#;
        assert!(serde_json::from_str::<WingEvent>(missing).is_err());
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
                    "an absent optional field must deserialize to None"
                );
                assert_eq!(provider_name, None);
                assert_eq!(
                    model_display_name, None,
                    "an absent optional field must deserialize to None"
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
        let absent = r#"{
            "type": "sync_session",
            "session_id": "s1",
            "status": "idle",
            "messages": [],
            "pending_user_messages": [],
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
        let event: WingEvent = serde_json::from_str(absent).unwrap();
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

    /// The window's fields are required: a payload without them is a protocol
    /// error (the gateway always windows), not "starts at line 1".
    #[test]
    fn diff_content_requires_its_window_and_correlation_fields() {
        for missing in ["old_start_line", "new_start_line", "tool_call_id"] {
            let mut payload = serde_json::json!({
                "type": "diff_content",
                "path": "src/main.rs",
                "old_text": "fn old() {}",
                "new_text": "fn new() {}",
                "old_start_line": 1,
                "new_start_line": 1,
                "tool_call_id": "tc-1",
                "created_at": "2025-01-01T00:00:00",
                "session_id": "abc",
                "request_id": "req8",
            });
            payload.as_object_mut().unwrap().remove(missing);
            assert!(
                serde_json::from_value::<WingEvent>(payload).is_err(),
                "missing {missing} must fail to decode"
            );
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

    /// `tool_media` is required: the gateway always states it (`[]` = no media),
    /// so an absent key or an explicit null is a protocol error rather than
    /// "assume empty".
    #[test]
    fn tool_call_result_requires_tool_media() {
        let frame = |media: Option<&str>| {
            let mut payload = serde_json::json!({
                "type": "tool_call_result",
                "tool_name": "Bash",
                "tool_args": {},
                "tool_call_id": "tc-1",
                "tool_result": "ok",
                "tool_success": true,
                "created_at": "2025-01-01T00:00:00",
                "session_id": "abc",
                "request_id": "req20",
            });
            match media {
                Some(raw) => payload["tool_media"] = serde_json::from_str(raw).unwrap(),
                None => {
                    payload.as_object_mut().unwrap().remove("tool_media");
                }
            }
            serde_json::from_value::<WingEvent>(payload)
        };
        assert!(frame(None).is_err(), "an absent key must fail to decode");
        assert!(frame(Some("null")).is_err(), "an explicit null must fail");

        // Nested nulls stay legal in the latest shape: `wire_dump` strips only
        // top-level nulls, so a reference's `name` arrives as `null` or absent.
        match frame(Some(
            r#"[{"id":"aa","mime":"image/png","bytes":7,"width":1,"height":2,"name":null}]"#,
        )) {
            Ok(WingEvent::ToolCallResult { tool_media, .. }) => {
                assert_eq!(tool_media.len(), 1);
                assert_eq!(tool_media[0].name, None, "explicit null degrades to None");
            }
            other => panic!("expected ToolCallResult, got {other:?}"),
        }
        match frame(Some(
            r#"[{"id":"bb","mime":"image/webp","bytes":8,"width":3,"height":4}]"#,
        )) {
            Ok(WingEvent::ToolCallResult { tool_media, .. }) => {
                assert_eq!(tool_media[0].name, None, "absent key degrades to None");
                assert_eq!(tool_media[0].mime, "image/webp");
            }
            other => panic!("expected ToolCallResult, got {other:?}"),
        }

        // One malformed entry is dropped; the frame and its sibling survive.
        match frame(Some(
            r#"[{"id":"bad"},{"id":"cc","mime":"image/png","bytes":9,"width":1,"height":1}]"#,
        )) {
            Ok(WingEvent::ToolCallResult { tool_media, .. }) => {
                assert_eq!(tool_media.len(), 1);
                assert_eq!(tool_media[0].id, "cc");
            }
            other => panic!("expected ToolCallResult, got {other:?}"),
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

    /// 缓存账本探针的三个可选字段（契约）：带字段的帧可读，缺字段的旧帧照样解码成功。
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

        // 三个键都不发 → 理论水位未知（None）、判定为空串，其余字段照旧可用。
        let absent = r#"{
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
        let event: WingEvent = serde_json::from_str(absent).unwrap();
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
        let nulled = absent.replace(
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
    fn user_message_events_round_trip_sender() {
        use serde_json::json;

        for kind in [
            "user_message_queued",
            "user_message_accepted",
            "user_message_committed",
        ] {
            let mut frame = json!({
                "type": kind,
                "content": "body",
                "origin_request_id": "req-42",
                "origin_request_ids": ["req-42"],
                "message_uuid": "msg",
                "created_at": "2025-01-01T00:00:00",
                "request_id": "req-turn",
            });
            for (wire, expected) in [
                (None, None),
                (Some(serde_json::Value::Null), None),
                (Some(json!("wake")), Some(MessageSender::Wake)),
            ] {
                if let Some(wire) = &wire {
                    frame["sender"] = wire.clone();
                }
                let event: WingEvent = serde_json::from_value(frame.clone()).unwrap();
                let sender = match &event {
                    WingEvent::UserMessageQueued { message, .. } => message.sender,
                    WingEvent::UserMessageAccepted { sender, .. }
                    | WingEvent::UserMessageCommitted { sender, .. } => *sender,
                    _ => panic!("unexpected event {event:?}"),
                };
                assert_eq!(sender, expected, "{kind}");
                let encoded = serde_json::to_value(event).unwrap();
                assert_eq!(
                    encoded.get("sender"),
                    wire.as_ref().filter(|value| !value.is_null())
                );
            }
        }
    }

    #[test]
    fn user_message_events_round_trip_origin_independently_of_sender() {
        use serde_json::json;

        for kind in [
            "user_message_queued",
            "user_message_accepted",
            "user_message_committed",
        ] {
            let frame = json!({
                "type": kind,
                "content": "body",
                "origin_request_id": "req-42",
                "origin_request_ids": ["req-42"],
                "message_uuid": "msg",
                "sender": "wake",
                "origin_session_id": "source-session",
                "created_at": "2025-01-01T00:00:00",
                "request_id": "req-turn",
            });
            let event: WingEvent = serde_json::from_value(frame).unwrap();
            let (sender, origin) = match &event {
                WingEvent::UserMessageQueued { message, .. } => {
                    (message.sender, message.origin_session_id.as_deref())
                }
                WingEvent::UserMessageAccepted {
                    sender,
                    origin_session_id,
                    ..
                } => (*sender, origin_session_id.as_deref()),
                WingEvent::UserMessageCommitted {
                    sender,
                    origin_session_id,
                    ..
                } => (*sender, origin_session_id.as_deref()),
                _ => panic!("unexpected event {event:?}"),
            };
            assert_eq!(sender, Some(MessageSender::Wake), "{kind}");
            assert_eq!(origin, Some("source-session"), "{kind}");
            let encoded = serde_json::to_value(event).unwrap();
            assert_eq!(encoded["sender"], "wake", "{kind}");
            assert_eq!(encoded["origin_session_id"], "source-session", "{kind}");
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

    // ── Wire frames after null/storage-field stripping (lean-event-log) ──
    // The backend `wire_dump` strips storage-only fields (role / parent_uuid / unzip_last_uuid / target /
    // persist) and every null-valued field; these lock that the Rust mirror still parses such frames.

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
            "old_start_line": 1,
            "new_start_line": 1,
            "tool_call_id": "tc-new",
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
                assert_eq!(tool_call_id, "tc-new");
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
        // The replay materials are optional within one version: a frame carrying only committed messages parses
        // and degrades to "replay committed only". `status` and `pending_user_messages` are not part of that
        // tolerance — both are required (see `sync_session_status_is_required_and_strict`).
        let json = r#"{
            "type": "sync_session",
            "session_id": "s1",
            "status": "idle",
            "messages": [{"role": "user", "content": "hi"}],
            "pending_user_messages": [],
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
        // `SyncSession` carries `session_id` as a **named** field: serde's flatten only sees the leftover keys,
        // so the flattened meta never holds this id. `session_id()` must read the named field — frontends route
        // the replay snapshot by it (wing acp's `SessionHub::dispatch`).
        let json = r#"{
            "type": "sync_session",
            "session_id": "s1",
            "status": "idle",
            "pending_user_messages": [],
            "created_at": "2025-01-01T00:00:00",
            "request_id": "req4"
        }"#;
        let event: WingEvent = serde_json::from_str(json).unwrap();
        assert_eq!(event.session_id(), Some("s1"));

        // 缺 key → 与 meta 口径一致：None（不是空串）。
        let bare = r#"{
            "type": "sync_session",
            "status": "idle",
            "pending_user_messages": [],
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
                     "pending_user_messages": [],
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
        // The snapshot must *state* the turn state: a payload without the field, or with a value this build
        // does not know, is a protocol error (CLI and gateway ship as one version) — it must not silently
        // decode to "idle", which is exactly the inference this field exists to remove.
        let missing = r#"{
            "type": "sync_session",
            "session_id": "s1",
            "messages": [],
            "pending_user_messages": [],
            "created_at": "2026-01-01T00:00:00",
            "request_id": "req"
        }"#;
        assert!(
            serde_json::from_str::<WingEvent>(missing).is_err(),
            "a sync_session without status must fail to decode"
        );

        // The queue is required too: "absent" is not "nothing queued" (that is
        // what the empty list says), so a frame without it is a protocol error.
        let no_queue = r#"{
            "type": "sync_session",
            "session_id": "s1",
            "status": "idle",
            "messages": [],
            "created_at": "2026-01-01T00:00:00",
            "request_id": "req"
        }"#;
        assert!(
            serde_json::from_str::<WingEvent>(no_queue).is_err(),
            "a sync_session without pending_user_messages must fail to decode"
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
            "pending_user_messages": [],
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

    /// The ask's `questions` list is required: the producers always state it, so
    /// an absent key is a protocol error rather than "no questions".
    #[test]
    fn ask_requires_its_questions() {
        let json = r#"{
            "type": "ask",
            "tool_call_id": "tc-ask",
            "created_at": "2026-01-01T00:00:00+00:00",
            "request_id": "req-ask"
        }"#;
        assert!(serde_json::from_str::<WingEvent>(json).is_err());

        // `tool_call_id` is required too: an ask without it cannot be routed.
        let no_id = r#"{
            "type": "ask",
            "questions": [{"id": "q1", "question": "proceed?"}],
            "created_at": "2026-01-01T00:00:00+00:00",
            "request_id": "req-ask"
        }"#;
        assert!(serde_json::from_str::<WingEvent>(no_id).is_err());

        // An explicit empty list decodes; the frontends answer it cancelled.
        let empty = json.replace(
            r#""tool_call_id": "tc-ask","#,
            r#""tool_call_id": "tc-ask", "questions": [],"#,
        );
        match serde_json::from_str::<WingEvent>(&empty) {
            Ok(WingEvent::Ask { questions, .. }) => assert!(questions.is_empty()),
            other => panic!("expected Ask, got {other:?}"),
        }
    }

    #[test]
    fn deserialize_ask_event_with_panel_questions() {
        // tools.Question uses camel-case multiSelect and options with label and description.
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

    /// An ask round is two event types: `ask` (open) and `ask_settled` (how it
    /// ended, with the verbatim answer). `ask` carries no settlement fields, and
    /// the settlement's `state` is required with a strict four-value vocabulary —
    /// there is no `pending`, because open *is* `ask`.
    #[test]
    fn ask_and_ask_settled_are_two_shapes() {
        // The open half: no `state`, no `answer` — and a stray one is not silently
        // swallowed into a settlement.
        let open = r#"{
            "type": "ask",
            "tool_call_id": "tc-ask",
            "questions": [{"id": "q1", "question": "proceed?"}],
            "created_at": "2026-01-01T00:00:00",
            "request_id": "req-ask"
        }"#;
        match serde_json::from_str::<WingEvent>(open).unwrap() {
            WingEvent::Ask {
                tool_call_id,
                questions,
                ..
            } => {
                assert_eq!(tool_call_id, "tc-ask");
                assert_eq!(questions.len(), 1);
            }
            other => panic!("expected Ask, got {other:?}"),
        }

        // Every documented settlement state decodes (explicit null answer = absent).
        for (raw, expected) in [
            ("answered", AskEndState::Answered),
            ("cancelled", AskEndState::Cancelled),
            ("expired", AskEndState::Expired),
            ("interrupted", AskEndState::Interrupted),
        ] {
            let json = format!(
                r#"{{"type": "ask_settled", "tool_call_id": "tc", "questions": [],
                     "state": "{raw}", "answer": null,
                     "created_at": "2026-01-01T00:00:00", "request_id": "req"}}"#
            );
            match serde_json::from_str::<WingEvent>(&json).unwrap() {
                WingEvent::AskSettled { state, answer, .. } => {
                    assert_eq!(state, expected, "raw {raw:?}");
                    assert_eq!(answer, None);
                }
                other => panic!("expected AskSettled, got {other:?}"),
            }
        }

        // A settlement carries the verbatim answer and repeats the questions.
        let settled = r#"{
            "type": "ask_settled",
            "tool_call_id": "tc-ask",
            "questions": [{"id": "q1", "question": "proceed?"}],
            "state": "answered",
            "answer": "Proceed: y",
            "created_at": "2026-01-01T00:00:00",
            "request_id": "req-ask"
        }"#;
        match serde_json::from_str::<WingEvent>(settled).unwrap() {
            WingEvent::AskSettled {
                state,
                answer,
                questions,
                ..
            } => {
                assert_eq!(state, AskEndState::Answered);
                assert_eq!(answer.as_deref(), Some("Proceed: y"));
                assert_eq!(questions.len(), 1);
            }
            other => panic!("expected AskSettled, got {other:?}"),
        }

        // Unknown state = version mismatch, not "guess what the card means".
        let future = settled.replace("\"answered\"", "\"abandoned\"");
        assert!(serde_json::from_str::<WingEvent>(&future).is_err());

        // `pending` is not a settlement (it is the `ask` event itself).
        let pending = settled.replace("\"answered\"", "\"pending\"");
        assert!(serde_json::from_str::<WingEvent>(&pending).is_err());

        // Nor is a settlement without `state`: every producer states it.
        let mut bare: serde_json::Value = serde_json::from_str(settled).unwrap();
        bare.as_object_mut().unwrap().remove("state");
        assert!(
            serde_json::from_value::<WingEvent>(bare).is_err(),
            "an ask_settled frame without `state` must fail to decode"
        );
    }

    /// `settings_changed`：全字段解码，且**缺字段也能解码**
    /// （全局事件不带 session_id）——面板只按指纹比对。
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

    // ---- aside ----

    /// `aside_started`：只有 `purpose` + 元数据（不带用户原文）。可空字段缺席也成立。
    #[test]
    fn deserialize_aside_started_event() {
        let json = r#"{
            "type": "aside_started",
            "purpose": "btw",
            "created_at": "2026-01-02T03:04:05.123456",
            "session_id": "20260102-030405-a1b2c3d4",
            "request_id": "req-aside-1"
        }"#;
        let event: WingEvent = serde_json::from_str(json).unwrap();
        match &event {
            WingEvent::AsideStarted { purpose, meta } => {
                assert_eq!(purpose, "btw");
                assert_eq!(meta.request_id, "req-aside-1");
                assert_eq!(meta.session_id.as_deref(), Some("20260102-030405-a1b2c3d4"));
            }
            other => panic!("expected AsideStarted, got {other:?}"),
        }
        assert_eq!(event.event_type(), "aside_started");

        // `purpose` 缺席 = 未声明，不是协议错误（`#[serde(default)]`）。
        let bare = json.replace(r#""purpose": "btw","#, "");
        match serde_json::from_str::<WingEvent>(&bare) {
            Ok(WingEvent::AsideStarted { purpose, .. }) => assert!(purpose.is_empty()),
            other => panic!("expected AsideStarted, got {other:?}"),
        }
    }

    /// `aside_delta`：`kind` 是**必填的封闭词表**（`text` / `reasoning`）。
    ///
    /// 这个事件形态与镜像同批发布：缺字段 / 空串 / 未知值都是版本不一致，必须在解码处
    /// 炸——把思考静默画进正文（或反过来）比一条报错难查得多。
    #[test]
    fn deserialize_aside_delta_event() {
        let json = r#"{
            "type": "aside_delta",
            "purpose": "btw",
            "kind": "reasoning",
            "content": "look at the lockfile",
            "created_at": "2026-01-02T03:04:05.123456",
            "session_id": "20260102-030405-a1b2c3d4",
            "request_id": "req-aside-1"
        }"#;
        let event: WingEvent = serde_json::from_str(json).unwrap();
        match &event {
            WingEvent::AsideDelta {
                kind,
                content,
                meta,
                ..
            } => {
                assert_eq!(*kind, AsideDeltaKind::Reasoning);
                assert_eq!(content, "look at the lockfile");
                assert_eq!(meta.request_id, "req-aside-1");
            }
            other => panic!("expected AsideDelta, got {other:?}"),
        }
        assert_eq!(event.event_type(), "aside_delta");

        // 正文通道照常解码。
        let text = json.replace(r#""kind": "reasoning","#, r#""kind": "text","#);
        match serde_json::from_str::<WingEvent>(&text) {
            Ok(WingEvent::AsideDelta { kind, .. }) => {
                assert_eq!(kind, AsideDeltaKind::Text);
            }
            other => panic!("expected AsideDelta, got {other:?}"),
        }

        // 缺字段 / 空串 / 未知值：一律解码失败（没有兜底分支）。
        for broken in [
            json.replace(r#""kind": "reasoning","#, ""),
            json.replace(r#""kind": "reasoning","#, r#""kind": "","#),
            json.replace(r#""kind": "reasoning","#, r#""kind": "thinking","#),
        ] {
            assert!(
                serde_json::from_str::<WingEvent>(&broken).is_err(),
                "an aside_delta without a valid kind must fail to decode: {broken}"
            );
        }
    }

    /// `aside_done`：终局全字段解码；可空字段缺席（`wire_dump` 剥顶层 null）也成立。
    #[test]
    fn deserialize_aside_done_event() {
        let json = r#"{
            "type": "aside_done",
            "purpose": "btw",
            "content": "because the fixture is stale",
            "reasoning_content": "the fixture is generated",
            "stop_reason": "end_turn",
            "prompt_tokens": 1200,
            "completion_tokens": 80,
            "cached_tokens": 1000,
            "tools_ignored": ["Bash"],
            "cache_expected_tokens": 1000,
            "cache_verdict": "hit",
            "duration_ms": 1234,
            "model": "qwen4-max",
            "created_at": "2026-01-02T03:04:05.123456",
            "session_id": "20260102-030405-a1b2c3d4",
            "request_id": "req-aside-1"
        }"#;
        let event: WingEvent = serde_json::from_str(json).unwrap();
        match &event {
            WingEvent::AsideDone {
                content,
                reasoning_content,
                stop_reason,
                prompt_tokens,
                completion_tokens,
                cached_tokens,
                tools_ignored,
                cache_expected_tokens,
                cache_verdict,
                duration_ms,
                model,
                meta,
                ..
            } => {
                assert_eq!(content, "because the fixture is stale");
                assert_eq!(
                    reasoning_content.as_deref(),
                    Some("the fixture is generated")
                );
                assert_eq!(stop_reason.as_deref(), Some("end_turn"));
                assert_eq!(*prompt_tokens, 1200);
                assert_eq!(*completion_tokens, 80);
                assert_eq!(*cached_tokens, 1000);
                assert_eq!(tools_ignored, &["Bash"]);
                assert_eq!(*cache_expected_tokens, Some(1000));
                assert_eq!(cache_verdict, "hit");
                assert_eq!(*duration_ms, 1234);
                assert_eq!(model, "qwen4-max");
                assert_eq!(meta.request_id, "req-aside-1");
            }
            other => panic!("expected AsideDone, got {other:?}"),
        }
        assert_eq!(event.event_type(), "aside_done");

        // 最小值形态：所有可空字段缺席（探针关闭 / 无工具调用 / 无 reason），
        // 只剩 `content` 与元数据 —— 不许报错。
        let minimal = r#"{
            "type": "aside_done",
            "content": "",
            "created_at": "2026-01-02T03:04:05.123456",
            "request_id": "req-aside-2"
        }"#;
        match serde_json::from_str::<WingEvent>(minimal) {
            Ok(WingEvent::AsideDone {
                content,
                reasoning_content,
                cache_expected_tokens,
                cache_verdict,
                tools_ignored,
                ..
            }) => {
                assert!(content.is_empty());
                assert_eq!(reasoning_content, None);
                assert_eq!(cache_expected_tokens, None);
                assert!(cache_verdict.is_empty());
                assert!(tools_ignored.is_empty());
            }
            other => panic!("expected AsideDone, got {other:?}"),
        }
    }

    /// `aside_failed`：失败可见（文案必带）；`message` 缺席降级为空串而不是解码失败。
    #[test]
    fn deserialize_aside_failed_event() {
        let json = r#"{
            "type": "aside_failed",
            "purpose": "btw",
            "message": "model returned no text",
            "created_at": "2026-01-02T03:04:05.123456",
            "session_id": "20260102-030405-a1b2c3d4",
            "request_id": "req-aside-1"
        }"#;
        let event: WingEvent = serde_json::from_str(json).unwrap();
        match &event {
            WingEvent::AsideFailed {
                purpose, message, ..
            } => {
                assert_eq!(purpose, "btw");
                assert_eq!(message, "model returned no text");
            }
            other => panic!("expected AsideFailed, got {other:?}"),
        }
        assert_eq!(event.event_type(), "aside_failed");
    }

    /// 四个 aside 变体与其它事件同一条元数据契约：缺 `request_id` 解码失败
    /// （没有关联 id 的旁路事件无法被任何客户端认领）。
    #[test]
    fn aside_events_require_a_request_id() {
        for ty in [
            r#""type": "aside_started""#,
            r#""type": "aside_delta", "content": "x""#,
            r#""type": "aside_done", "content": "x""#,
            r#""type": "aside_failed", "message": "x""#,
        ] {
            let json = format!(r#"{{{ty}, "created_at": "2026-01-02T03:04:05.123456"}}"#);
            assert!(
                serde_json::from_str::<WingEvent>(&json).is_err(),
                "an aside event without request_id must fail to decode: {json}"
            );
        }
    }
}
