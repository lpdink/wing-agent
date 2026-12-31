//! HTTP request and response types mirrored from the gateway.

use std::collections::HashMap;

use serde::{Deserialize, Serialize};

// ============================================================
// Shared data types
// ============================================================

/// Session 摘要信息（用于列表/详情）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionInfo {
    pub id: String,
    pub name: Option<String>,
    /// 创建时刻——网关本地 naive ISO 字符串（与 `last_interaction` 同口径，
    /// 无时区偏移）。客户端零消费，按不透明可选字符串携带：不做时间解析，
    /// 避免把「无偏移」误判成解码错误而拖垮整张列表。
    pub created_at: Option<String>,
    pub template_name: Option<String>,
    pub workspace: Option<String>,
    /// 创建该会话的父会话 id（血缘：谁创建了我）；
    /// 根会话（用户直接创建）为 None。**弱引用**：不保证父会话当前可解析。
    /// 缺省 = 根会话（没有父）。
    #[serde(default)]
    pub parent_session_id: Option<String>,
    pub last_interaction: Option<String>,
    /// 最近一次收口轮次的结束时刻（本地 naive ISO，与 `last_interaction` 同口径）。
    /// 列表按不透明字符串携带 `last_turn_end`。
    #[serde(default)]
    pub last_turn_end: Option<String>,
    /// 最近收口轮次的 subtype（success / error_during_execution / error_max_turns）。
    /// 列表按不透明字符串携带 `last_turn_subtype`。
    #[serde(default)]
    pub last_turn_subtype: Option<String>,
    /// 运行时状态: inactive|idle|working|waiting（缺省为空串时，前端降级为 inactive）。
    #[serde(default)]
    pub status: String,
    /// 会话级标签（插入序；无标签为空数组）。
    #[serde(default)]
    pub tags: Vec<String>,
    /// 每个标签的记录（键集 ⊆ tags）；当前含 `added_at` 打标时间。缺省为空表。
    #[serde(default)]
    pub tag_meta: HashMap<String, TagMeta>,
    /// 会话生效模型的**引用词**（∈ 配置声明的 id 空间）；身份字段。
    /// 未加载的会话按 resume 链解析盘上记录，解析不出的降级路径为 None。
    #[serde(default)]
    pub model_id: Option<String>,
    /// 生效模型的调用名（发给上游的值；展示回落素材）。未解析时为 None。
    #[serde(default)]
    pub model_name: Option<String>,
    /// 承载该模型的 provider 名（运行期事实）；未解析时为 None。
    #[serde(default)]
    pub provider_name: Option<String>,
    /// `model_name` 的展示名（网关配置声明）；未声明时为 None。
    /// 展示层专用——身份是 `model_id`（与 `AgentInfo` / `/api/session/info`
    /// 同一口径）。
    #[serde(default)]
    pub model_display_name: Option<String>,
}

/// 单个标签的记录（`SessionMetadata.tag_meta` 的值）。
///
/// 值是**对象**（面向增量：后续审计维度在此扩展）；当前只有 `added_at`
/// ——标签**实际加入**的时间（本地 naive ISO，与 `last_interaction` 同口径；
/// 幂等 no-op 不刷新，移除即删记录）。时间缺失 / 不可解析 = 未知，
/// 消费方自行降级。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TagMeta {
    #[serde(default)]
    pub added_at: Option<String>,
}

/// Agent 配置信息。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentInfo {
    pub model_name: String,
    /// 模型的**引用词**（∈ 配置声明的 id 空间）——前端的选择态 / 匹配以它为准。
    /// 降级路径（记录的 id 已从配置删除且反查不中）为 None，
    /// 前端容忍：展示回落 `model_display_name`‖`model_name`，picker 无标记。
    #[serde(default)]
    pub model_id: Option<String>,
    pub system_prompt: Option<String>,
    #[serde(default)]
    pub tools: Vec<String>,
    #[serde(default)]
    pub skills: Vec<String>,
    #[serde(default)]
    pub rules: Vec<String>,
    pub workspace: Option<String>,
    /// 当前活跃 provider 的名称（运行期事实）；降级路径缺失时为 None。
    #[serde(default)]
    pub provider_name: Option<String>,
    /// `model_name` 的展示名（网关配置声明）；未声明时为 None。
    /// 展示层专用——身份是 `model_id`。
    #[serde(default)]
    pub model_display_name: Option<String>,
}

/// 媒体引用，与网关的 `httpapi.MediaRef` 共用字段。
///
/// 同一份线格式出现在三个方向：WS `ClientRequest.media`（上行）、
/// `POST /api/session/media` 的响应 `media`（上行回执）、`tool_call_result.tool_media`（下行）。
/// 因此只定义这一份（与 `SessionUsage` 同一条纪律：两份定义必然漂移）。
///
/// `id` 是字节的 sha256 hex，也就是存储键；`name` 是展示名（basename），旧载荷上缺席、
/// 也可能显式 `null`（wire 只剥顶层 null，嵌套 null 原样在线）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MediaRef {
    pub id: String,
    /// `image/png` | `image/jpeg` | `image/webp` | `image/gif`。
    pub mime: String,
    /// 原始字节数。
    pub bytes: u64,
    pub width: u32,
    pub height: u32,
    #[serde(default)]
    pub name: Option<String>,
}

// ============================================================
// Session 生命周期 — Request
// ============================================================

/// Agent 参数覆盖。所有字段可选，`None` 表示不覆盖（保留 template 值）。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AgentOverride {
    /// 覆盖模型（引用 `providers[].models` 的 id）；未命中由网关报错（400）。
    /// provider 是运行期事实，随映射而来——不再是覆盖字段。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub system_prompt: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub append_system_prompt: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tools: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_turns: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub yolo: Option<bool>,
}

/// Resolve the agent configuration for a composer without opening a session.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ResolveAgentRequest {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub template: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent: Option<AgentOverride>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub thinking: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub workspace: Option<String>,
}

/// An entry point in the gateway's workspace browser.
#[derive(Debug, Clone, Deserialize)]
pub struct WorkspaceRoot {
    pub path: String,
    pub kind: String,
}

/// Resolved agent configuration preview before session creation.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ResolvedAgent {
    pub template_name: String,
    pub model: String,
    pub model_id: Option<String>,
    pub provider_name: Option<String>,
    pub model_display_name: Option<String>,
    pub api_url: String,
    pub thinking: bool,
    pub reasoning_effort: Option<String>,
    pub yolo: bool,
    pub tools: Vec<String>,
    pub context_window_tokens: i64,
    pub keep_recent_tokens: i64,
    pub system_prompt: String,
    pub skills_info: String,
    pub skills: Vec<String>,
    pub rules: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CreateSessionRequest {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub template_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub workspace: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent: Option<AgentOverride>,
    /// Session thinking override. `None` uses the provider baseline.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub thinking: Option<bool>,
    /// Storage backend: "file" (default, durable) | "memory" (ephemeral).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub backend: Option<String>,
    /// Tags attached at creation (validation identical to `/api/session/tag`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tags: Option<Vec<String>>,
    /// Session title attached at creation (born named: same request as the
    /// create — no "visible but still unnamed" window). Blank / non-UTF-8 is a
    /// 400; ignored when the request adopts an existing session (rename it with
    /// `wing update <sid> --title`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// Requested session id — **create-or-adopt**: when the id does not exist
    /// the new session gets exactly this id; when it exists (in memory or in
    /// any store) the existing session is adopted (resume semantics, with the
    /// `agent` override applied as the resume subset). `None` = the backend
    /// generates an id (the default).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    /// Parent session id (lineage: who created this session). The CLI fills it
    /// from `WING_SESSION_ID` when it runs inside an agent's shell; explicit
    /// callers may set any well-formed id. Ignored when the request adopts an
    /// existing session (resume semantics).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent_session_id: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ResumeSessionRequest {
    pub session_id: String,
    /// Resume-time override: only `model_id` / `effort` / `tools` are applied
    /// (the rest would change the conversation prefix).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent: Option<AgentOverride>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ForkSessionRequest {
    pub source_session_id: String,
    pub target_uuid: String,
}

// ============================================================
// 订阅管理 — Request
// ============================================================

#[derive(Debug, Clone, Serialize)]
pub struct SubscribeRequest {
    pub session_id: String,
    /// Absent uses the gateway default. `false` subscribes to live events only.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub replay: Option<bool>,
    /// Whitelist of **live** event `type` names (the gateway's `EVENT_TYPES`).
    ///
    /// Absent = every event type (the gateway default); `Some(vec![])` = none of
    /// them — not "all". Only filters session-scoped live events: the
    /// `sync_session` snapshot is governed by `replay` alone. An unknown name is
    /// a 400 from the gateway, never silently dropped.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kinds: Option<Vec<String>>,
}

#[derive(Debug, Clone, Serialize)]
pub struct UnsubscribeRequest {
    pub session_id: String,
}

// ============================================================
// 消息发送 — Request
// ============================================================

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SendMessageRequest {
    pub session_id: String,
    pub content: String,
    /// Client correlation ID. The gateway generates one when omitted.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub request_id: Option<String>,
    /// Uploaded media references for this submission.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub media: Option<Vec<MediaRef>>,
    /// When replying to an Ask event, its tool_call_id — routes the message
    /// to the matching feedback waiter instead of the session inbox.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
    /// Who is sending this (`WING_SESSION_ID` inside an agent's shell).
    ///
    /// A **fact, not a rendering choice**: the body is sent verbatim. For inbox
    /// messages the gateway stores the field on the message and prepends one
    /// `[wing] comes from wing session: <sid>` line at request serialization;
    /// targeted replies (`tool_call_id`) never enter history — their origin is
    /// recorded in the audit trail. Absent = no sender declared.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub origin_session_id: Option<String>,
}

// ============================================================
// Session 操作 — Request
// ============================================================

#[derive(Debug, Clone, Serialize)]
pub struct CompactRequest {
    pub session_id: String,
    /// Optional user-directed compaction focus, appended to the compact
    /// prompt (e.g. "keep architecture decisions and pending TODOs").
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instruction: Option<String>,
}

/// `POST /api/session/aside` 请求——旁路提问（`/btw`）一次模型调用。
///
/// `request_id` 是客户端生成的关联 id（1–64 ASCII 字母数字/下划线/连字符）；缺省由
/// 网关生成，响应与全部 `aside_*` 事件回显同一个值。`None` 时**省略这个键**（与
/// `CompactRequest.instruction` 同口径：缺席 = 让服务端决定）。
#[derive(Debug, Clone, Serialize)]
pub struct AsideRequest {
    pub session_id: String,
    pub content: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_id: Option<String>,
}

/// 旁路调用的 token 用量（**不进**会话账本 `metadata.usage`）。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct AsideUsage {
    #[serde(default)]
    pub prompt_tokens: i64,
    #[serde(default)]
    pub completion_tokens: i64,
    /// prompt 中被缓存命中的 token 数（provider 报告）。
    #[serde(default)]
    pub cached_tokens: i64,
}

/// `POST /api/session/aside` 响应——旁路答案的**权威副本**（事件漏帧 / 断流时的兜底）。
///
/// `ok` 和 `request_id` 必填。网关若改名带 `#[serde(default)]` 的字段，客户端可能
/// 静默回落到默认值（`content` 变空串 → 卡片显示 `(no answer)`）。跨语言契约因此
/// 由真序列化 fixture 钉住：`tests/fixtures/aside_response_wire.json`（每个字段都取
/// 非默认值）+ `tests/wire_contract.rs` 的逐字段断言。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AsideResponse {
    pub ok: bool,
    /// 本次旁路的 ID（与请求给出的 `request_id`、全部 `aside_*` 事件同一个值）。
    pub request_id: String,
    /// 答案全文。
    #[serde(default)]
    pub content: String,
    #[serde(default)]
    pub stop_reason: Option<String>,
    /// 模型试图调用、被丢弃的工具名（旁路永不执行工具）。
    #[serde(default)]
    pub tools_ignored: Vec<String>,
    #[serde(default)]
    pub usage: AsideUsage,
    /// 理论可命中 token（没有参照时为 None）。
    #[serde(default)]
    pub cache_expected_tokens: Option<i64>,
    /// 缓存判定词表（空串 = 未记账 / 探针关闭）。
    #[serde(default)]
    pub cache_verdict: String,
    #[serde(default)]
    pub duration_ms: i64,
}

#[derive(Debug, Clone, Serialize)]
pub struct InterruptRequest {
    pub session_id: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct ReleaseRequest {
    pub session_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReleaseResponse {
    pub ok: bool,
    /// 本次调用是否真的把会话逐出了内存（false = 本就不在内存，幂等）。
    pub released: bool,
    /// 结果说明（released / not loaded）。
    pub detail: String,
}

/// `POST /api/session/archive` 请求——设置会话的归档状态。
#[derive(Debug, Clone, Serialize)]
pub struct ArchiveRequest {
    pub session_id: String,
    /// true = 归档（默认方向）；false = 恢复。
    pub archived: bool,
}

/// `POST /api/session/archive` 响应。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ArchiveResponse {
    pub ok: bool,
    pub session_id: String,
    /// 操作后的归档状态（请求要什么就是什么）。
    pub archived: bool,
    /// 本次调用是否真的移动了会话（false = 幂等 no-op）。
    pub changed: bool,
    /// 结果说明（archived / already archived / restored / not archived /
    /// nothing to archive）。
    pub detail: String,
}

/// 归档区条目（`GET /api/session/archive`；读索引，不扫会话目录）。
///
/// 字段是**归档时刻的事实快照** + 投影期补全的展示名（模型四件套与
/// `/api/session/list` 同一读法）。`archived_at` 可能为 None（索引重建路径
/// 不知道当时的时刻，不发明数字）。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ArchivedSession {
    pub id: String,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub workspace: Option<String>,
    #[serde(default)]
    pub template_name: Option<String>,
    #[serde(default)]
    pub last_interaction: Option<String>,
    #[serde(default)]
    pub archived_at: Option<String>,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default)]
    pub model_id: Option<String>,
    #[serde(default)]
    pub model_name: Option<String>,
    #[serde(default)]
    pub provider_name: Option<String>,
    #[serde(default)]
    pub model_display_name: Option<String>,
}

/// `GET /api/session/archive` 响应——归档条目（按最后交互时间降序）。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ArchivedSessionsResponse {
    #[serde(default)]
    pub sessions: Vec<ArchivedSession>,
}

#[derive(Debug, Clone, Serialize)]
pub struct RewindRequest {
    pub session_id: String,
    pub target_uuid: String,
}

// ============================================================
// Response types
// ============================================================

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CreateSessionResponse {
    pub session_id: String,
    pub template_name: String,
    pub workspace: Option<String>,
    /// Storage backend ("file" | "memory"). Required: the create response
    /// always states where the session lives.
    pub backend: String,
    /// The **resulting** parent session id (read back, not echoed — mirrors
    /// the `tags` read-back convention): `None` when the session has no parent.
    /// On the adopt path the request's parent is ignored (resume semantics)
    /// and this reflects the existing record.
    #[serde(default)]
    pub parent_session_id: Option<String>,
    /// The **resulting** session title (read back, not echoed): `None` when the
    /// session has no name yet. On the adopt path the request's title is
    /// ignored and this reflects the existing record.
    #[serde(default)]
    pub title: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ResumeSessionResponse {
    pub session_id: String,
    pub template_name: Option<String>,
    pub workspace: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ForkSessionResponse {
    pub session_id: String,
    pub draft: Option<String>,
}

/// 通用成功响应。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OkResponse {
    pub ok: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SendMessageResponse {
    pub ok: bool,
    pub request_id: String,
}

/// `POST /api/session/media` 的回执：`{"ok":true,"media":{id,mime,bytes,width,height,name?}}`。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UploadMediaResponse {
    pub ok: bool,
    pub media: MediaRef,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionListResponse {
    pub sessions: Vec<SessionInfo>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
/// 会话摘要及网关基准排序使用的 epoch 秒数。
pub struct SessionListRow {
    #[serde(flatten)]
    pub info: SessionInfo,
    pub sort_time: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionListSnapshot {
    /// 当前连接内递增的订阅代号。
    pub generation: u64,
    /// 初始快照的序号为 0。
    pub seq: u64,
    pub sessions: Vec<SessionListRow>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionListDelta {
    pub generation: u64,
    /// 同一订阅内连续递增。
    pub seq: u64,
    pub upsert: Vec<SessionListRow>,
    pub remove: Vec<String>,
    /// 归档列表已变更，可以重新读取归档条目。
    #[serde(default)]
    pub archive_changed: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionGetResponse {
    pub session_id: String,
    pub name: Option<String>,
    pub template_name: Option<String>,
    pub workspace: Option<String>,
    #[serde(default)]
    pub status: String,
    pub messages: Vec<serde_json::Value>,
    pub agent: Option<AgentInfo>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HealthResponse {
    pub service: String,
    pub status: String,
    pub version: String,
    /// 构建时注入的 commit hash（短）；dev 构建等没有注入时为 None。
    #[serde(default)]
    pub commit: Option<String>,
    pub uptime: i64,
}

// ============================================================
// Session 查询端点 Response
// ============================================================

/// 上下文统计信息。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ContextStatsInfo {
    pub message_count: i64,
    pub total_tokens: i64,
}

/// 会话用量与运行时长累计。`/api/session/info` 响应和 `sync_session` 事件共用 `usage` 形状。
///
/// 全零 = 还没有可用量记录——读取方不需要
/// Optional 分支。命中率 = `cached_tokens / prompt_tokens`、工作时长 =
/// `llm_time_ms + tool_time_ms` 由消费方推导（线格式不含派生值，客户端不会
/// 与服务端各自算一份）。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionUsage {
    /// 被消费进上下文的用户消息条数。
    #[serde(default)]
    pub user_messages: i64,
    /// 其中发送方明确标记为 `user` 的输入数（真人；编排注入 / 唤醒不计）。
    #[serde(default)]
    pub human_messages: i64,
    /// 完成的 LLM 调用次数（只覆盖 ReAct 循环内的调用；压缩等旁路调用不计）。
    #[serde(default)]
    pub llm_calls: i64,
    /// **真实执行**的工具调用次数（参数非法 / 未知工具的短路与中断合成的
    /// 结果都不计）。
    #[serde(default)]
    pub tool_calls: i64,
    /// 收尾的回合数。
    #[serde(default)]
    pub turns: i64,
    /// 输入 token 累计。
    #[serde(default)]
    pub prompt_tokens: i64,
    /// 输出 token 累计。
    #[serde(default)]
    pub completion_tokens: i64,
    /// 缓存命中 token 累计。
    #[serde(default)]
    pub cached_tokens: i64,
    /// LLM 调用总时长（毫秒；各次调用实测之和）。
    #[serde(default)]
    pub llm_time_ms: i64,
    /// 工具执行总时长（毫秒；并行工具按各自时长求和）。
    #[serde(default)]
    pub tool_time_ms: i64,
}

/// GET /api/session/info 响应——session 运行时状态。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionInfoResponse {
    /// 当前模型的调用名（发给上游的值；展示回落素材）。
    pub model: String,
    /// 当前模型的**引用词**（∈ 配置声明的 id 空间）；不可用时 None（id 已删除 / 反查不中）。
    /// 前端的选择态 / 匹配以它为准。
    #[serde(default)]
    pub model_id: Option<String>,
    /// 当前模型的 provider 名（运行期事实；未取到时 None）。
    #[serde(default)]
    pub provider_name: Option<String>,
    /// 当前模型的展示名（未声明为 None，前端回落 `model`）。
    #[serde(default)]
    pub model_display_name: Option<String>,
    /// The session's current agent template.
    pub template_name: Option<String>,
    pub api_url: String,
    pub tools: Vec<String>,
    /// 稳定工具选择列表（ref 格式；含暂时离线/未解析的引用）。
    /// 当前 Go 网关始终发送该字段（空列表为 `[]`）。
    pub tool_refs: Vec<String>,
    pub total_tokens: i64,
    pub context_window_tokens: i64,
    /// Effective recent-context budget for compaction.
    #[serde(default)]
    pub keep_recent_tokens: i64,
    pub thinking: bool,
    pub reasoning_effort: Option<String>,
    pub yolo: bool,
    pub session_name: Option<String>,
    #[serde(default)]
    pub workdir: Option<String>,
    /// 创建该会话的父会话 id（血缘）；根会话为 None。
    #[serde(default)]
    pub parent_session_id: Option<String>,
    /// 最近一次收口轮次的结束时刻（本地 naive ISO，与 `last_interaction` 同口径）。
    /// 不透明字符串：客户端不解析，只在 `wing wait` 里原样回显——调用方据此判断这个
    /// 结局是不是自己等的那一轮（中断收场不发 `turn_result`，字段会停在上一轮）。
    /// 缺键 = 该会话还没有收口过（`None`）。
    pub last_turn_end: Option<String>,
    /// 最近收口轮次的 subtype（success / error_during_execution / error_max_turns）。
    /// `/api/session/info` 自 #230 起一直在发；这个镜像此前没声明，serde 静默丢掉。
    /// 缺键 = 还没有收口过（`None`）。
    pub last_turn_subtype: Option<String>,
    #[serde(default)]
    pub status: String,
    pub context_stats: ContextStatsInfo,
    #[serde(default)]
    pub skills_info: String,
    #[serde(default)]
    pub skills: Vec<String>,
    #[serde(default)]
    pub rules: Vec<String>,
    #[serde(default)]
    pub system_prompt: String,
    /// 会话标签（插入序；无标签为空数组）。
    #[serde(default)]
    pub tags: Vec<String>,
    /// 每个标签的记录（键集 ⊆ tags）；当前含 `added_at` 打标时间。
    #[serde(default)]
    pub tag_meta: HashMap<String, TagMeta>,
    /// 会话用量与运行时长累计；不带 → None（读取方按零处理，与「没有用量」
    /// 同一语义）。
    #[serde(default)]
    pub usage: Option<SessionUsage>,
}

/// GET /api/session/status 响应——session 运行状态（轻量：4 个字段）。
///
/// 给「只要状态」的 1 Hz 轮询用（`wing wait` 的安全网）：`/api/session/info` 每次
/// 都重建 45 字段的完整快照（含 `system_prompt` / `skills_info` / `context_stats`，
/// 8 KB 量级），轮询方一个字段都用不上。字段与 `SessionInfoResponse` 同源同口径，
/// 只是不做投影。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionStatusResponse {
    /// 目标会话 id（回显，便于把并发轮询的响应对回请求）。
    pub session_id: String,
    /// 运行时状态为 `waiting`、`working` 或 `idle`。网关只查已加载的会话，
    /// 不在内存的会话返回 404，列表投影里的 `inactive` 不会出现。
    ///
    /// **必填**（不带 `#[serde(default)]`）。缺键或类型不符时，解码失败会让
    /// `wing wait` 的初始检查走现成的快速失败路径
    /// （`failed to get session status: …` + exit 1）。若给了缺省值，`status` 会
    /// 静默变成空串 → `is_idle("")` 永假 → 一直轮询到 `--timeout`。
    pub status: String,
    /// 最近一次收口轮次的结束时刻（本地 naive ISO，与 `last_interaction` 同口径）；
    /// 还没有收口过（含中断收场）为 None。
    #[serde(default)]
    pub last_turn_end: Option<String>,
    /// 该轮 `turn_result` 的 subtype（success / error_during_execution /
    /// error_max_turns，逐字透传；与 `last_turn_end` 同生同灭）。
    #[serde(default)]
    pub last_turn_subtype: Option<String>,
}

/// POST /api/session/compact 响应。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CompactResponse {
    pub ok: bool,
    #[serde(default)]
    pub original_tokens: i64,
    #[serde(default)]
    pub compressed_tokens: i64,
}

/// POST /api/session/rewind 响应。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RewindResponse {
    pub ok: bool,
    pub draft: Option<String>,
}

/// reload 端点中每一项的结果。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ReloadResultItem {
    pub name: String,
    pub ok: bool,
    pub detail: Option<String>,
}

/// POST /api/system/reload 响应。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ReloadResponse {
    pub ok: bool,
    #[serde(default)]
    pub results: Vec<ReloadResultItem>,
}

/// 单个可分叉/回退的消息节点信息。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BranchTargetInfo {
    pub uuid: String,
    pub content: String,
    #[serde(default = "default_role")]
    pub role: String,
}

fn default_role() -> String {
    "user".to_owned()
}

/// GET /api/session/branches 响应——可回退/分叉的消息节点列表。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BranchesResponse {
    #[serde(default)]
    pub targets: Vec<BranchTargetInfo>,
}

// ============================================================
// 缓存账本（GET /api/session/cache）
// ============================================================

// Nullable cache fields still require their key; explicit null decodes to None.
fn nullable<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    Option::<T>::deserialize(deserializer)
}

/// GET /api/session/cache 的会话级汇总。
///
/// 三个 rate 是**分数**（`0.881` = 88.1%），分母为 0 时服务端给 `null`——读取方
/// 因此必须能表达"无数据"而不是 0%（`—` 与 `0.0%` 是两个结论）。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CacheSummary {
    /// 账本里的调用条数（会话累计，不是本次 `calls` 的条数）。
    pub calls: i64,
    pub prompt_tokens: i64,
    pub cached_tokens: i64,
    /// 理论可命中 token 之和（只累加有参照的调用）。
    pub expected_tokens: i64,
    /// `Σ expected / Σ prompt`；分母为 0 → None。
    #[serde(deserialize_with = "nullable")]
    pub theory_rate: Option<f64>,
    /// `Σ cached / Σ prompt`；分母为 0 → None。
    #[serde(deserialize_with = "nullable")]
    pub actual_rate: Option<f64>,
    /// `Σ max(0, expected-cached)`（只统计 provider 欠账 / 块粒度两类）/ Σ prompt。
    #[serde(deserialize_with = "nullable")]
    pub provider_debt_rate: Option<f64>,
}

/// 一条分叉的补充事实（`rules:*` / `skills:*` 带来源文件；其余只有 sha 对照）。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CacheForkDetail {
    /// 网关随 `rules:*` 或 `skills:*` 分叉记录提供的来源路径。
    #[serde(deserialize_with = "nullable")]
    pub path: Option<String>,
    /// 来源文件的修改时间（本地 naive ISO；加载时采集）。
    #[serde(deserialize_with = "nullable")]
    pub mtime: Option<String>,
    #[serde(deserialize_with = "nullable")]
    pub size: Option<i64>,
    /// 记录时对照调用的时刻，随分叉行保留。`None` 仅为防御性回退。
    #[serde(deserialize_with = "nullable")]
    pub ref_ts: Option<String>,
    /// 分叉点两侧的段 hash（`modify` 时两者都存在；`insert` / `remove` 只有一侧有值）。
    #[serde(deserialize_with = "nullable")]
    pub sha_before: Option<String>,
    #[serde(deserialize_with = "nullable")]
    pub sha_after: Option<String>,
}

/// 一次**可点名**的前缀分叉（契约的 `fork` + 读取侧派生的 `blame`）。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CacheFork {
    /// 本次调用的时间戳（本地 naive ISO，毫秒）。
    pub ts: String,
    /// 分叉点在段列表里的下标。
    pub index: i64,
    /// 分叉处的 label（`remove` 时取参照侧）。
    pub label: String,
    /// `insert` | `remove` | `modify`（未知值原样带出——枚举的权威在后端）。
    pub kind: String,
    /// `external` | `tools` | `composition` | `compact` | `provider` | `cold`。
    ///
    /// 可空：后端把它声明为 `str | None`（派生值，判定不适用时给出 `null`）。
    #[serde(deserialize_with = "nullable")]
    pub blame: Option<String>,
    /// 用户能不能避开这次分叉（`null` = 该归因不适用：provider 欠账 / cold）。
    #[serde(deserialize_with = "nullable")]
    pub avoidable: Option<bool>,
    /// 这次分叉丢掉的 token（估算值，展示必须带 `≈`）；无参照 → None。
    #[serde(deserialize_with = "nullable")]
    pub tokens_lost: Option<i64>,
    /// 最近一条调用（分叉的对照侧）fork 点之后的段数（契约的 `len(C) - k`）。
    pub segments_affected: i64,
    pub verdict: String,
    pub detail: CacheForkDetail,
}

/// 账本里的一次调用（报告用投影）。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CacheCall {
    pub ts: String,
    pub model: String,
    /// `main` | `compact`。
    pub purpose: String,
    pub prompt: i64,
    pub cached: i64,
    /// 理论可命中；None = 无参照（cold / 前缀破碎）。
    #[serde(deserialize_with = "nullable")]
    pub expected: Option<i64>,
    pub verdict: String,
    pub fp: String,
}

/// GET /api/session/cache 响应——账本报告。
///
/// 会话不存在 / 无账本一律 `200` + 空 `forks` / `calls` + 全 0 summary（**不是 404**）：
/// 前端与 CLI 都按同一条路径渲染"还没数据"。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CacheReportResponse {
    pub session_id: String,
    pub summary: CacheSummary,
    /// 只含 `fork != null` 的调用，**新→旧**。
    pub forks: Vec<CacheFork>,
    /// 最近 N 次调用，**新→旧**。
    pub calls: Vec<CacheCall>,
}

// ============================================================
// 用量统计（GET /api/usage）
// ============================================================

/// 统计窗口（闭区间，`YYYY-MM-DD`；「一天」= 网关本地时区的 00:00–24:00）。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct UsageRange {
    /// 窗口起点（含）；`since=all` 时是网关算出的「有审计流水的第一天」。
    #[serde(default)]
    pub since: String,
    #[serde(default)]
    pub until: String,
    /// 审计流水（`audit_*` 三张表）最早的一天；没有任何审计行 → `None`。
    ///
    /// `None` 与「键缺席」同义：没有任何审计行。早于它的日子没有读数，
    /// 正是「token / 调用 / 消息统计从这里起」那句提示的依据。
    #[serde(default)]
    pub data_since: Option<String>,
}

/// 11 个计数：全零填充、永不省略、**不含派生值**（命中率 / 工时由消费方算）。
///
/// 某一维度上不可归因的度量也填 0（例如 `group_by=model` 的 `tool_calls`——工具行
/// 没有 model 列）：「0」在这里的含义是「不可归因」，不是「测得 0」。
/// `totals` 汇总整个窗口的用量，`origin` 维度的明细与总计共享读快照。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UsageMeasures {
    /// 桶内有 ≥1 条审计事实（LLM / 工具 / 用户消息）的不同会话数。
    #[serde(default)]
    pub sessions: i64,
    /// `user_message_accepted` 事件数（含编排方投递与唤醒信封）。
    #[serde(default)]
    pub user_messages: i64,
    /// 其中发送方明确标记为 `user` 的输入数。
    #[serde(default)]
    pub human_messages: i64,
    #[serde(default)]
    pub llm_calls: i64,
    /// 真实执行的工具调用次数。
    #[serde(default)]
    pub tool_calls: i64,
    /// 工具抛错 / 超时的次数（`Bash` 非零退出码也算）。
    #[serde(default)]
    pub tool_errors: i64,
    /// 输入 token（含缓存命中部分）。
    #[serde(default)]
    pub prompt_tokens: i64,
    #[serde(default)]
    pub completion_tokens: i64,
    /// 输入里命中缓存的部分。
    #[serde(default)]
    pub cached_tokens: i64,
    #[serde(default)]
    pub llm_time_ms: i64,
    #[serde(default)]
    pub tool_time_ms: i64,
}

impl UsageMeasures {
    /// 这个桶有**审计流水**吗（任一度量非零）。
    ///
    /// 空态判据全仓只有这一处：`wing info` 的 `—` 降级、仪表盘 TODAY 的零行抑制、
    /// 首次运行空态、`tree:` 行的存在性都吃它——「0」是一个读数，不画画像。
    pub fn has_flow(&self) -> bool {
        *self != UsageMeasures::default()
    }

    /// 这个桶消耗的 token（`prompt + completion`，含缓存重发）——排序与热力图的口径。
    pub fn tokens(&self) -> i64 {
        self.prompt_tokens.saturating_add(self.completion_tokens)
    }

    /// 工时（`llm_time_ms + tool_time_ms`）：并行工具会重叠，是上界内的估算。
    pub fn work_time_ms(&self) -> i64 {
        self.llm_time_ms.saturating_add(self.tool_time_ms)
    }

    /// 作用域差：`totals - 自身行` = 子孙的合计（`group_by=session&tree` 的用法）。
    ///
    /// `sessions` 在这里也是逐项相减——它只在「作用域 = 自身 ∪ 子孙」时才有意义
    /// （每个会话要么是自己、要么是子孙），不能当成通用的可减值。
    pub fn sub(&self, other: &UsageMeasures) -> UsageMeasures {
        UsageMeasures {
            sessions: self.sessions.saturating_sub(other.sessions),
            user_messages: self.user_messages.saturating_sub(other.user_messages),
            human_messages: self.human_messages.saturating_sub(other.human_messages),
            llm_calls: self.llm_calls.saturating_sub(other.llm_calls),
            tool_calls: self.tool_calls.saturating_sub(other.tool_calls),
            tool_errors: self.tool_errors.saturating_sub(other.tool_errors),
            prompt_tokens: self.prompt_tokens.saturating_sub(other.prompt_tokens),
            completion_tokens: self
                .completion_tokens
                .saturating_sub(other.completion_tokens),
            cached_tokens: self.cached_tokens.saturating_sub(other.cached_tokens),
            llm_time_ms: self.llm_time_ms.saturating_sub(other.llm_time_ms),
            tool_time_ms: self.tool_time_ms.saturating_sub(other.tool_time_ms),
        }
    }
}

/// 聚合结果的一行：桶的键 + 可选展示素材 + **扁平**的 11 个度量。
///
/// `key` 的语义随维度变（日期 / `provider/model` / session id / 工具名 / workspace /
/// 模板名 / `me`|`agents`）；`label` 只有 `model` 维度会填（配置里的展示名）；
/// `parent_session_id` 只有 `session` 维度会填（画血缘树用）。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct UsageRow {
    #[serde(default)]
    pub key: String,
    #[serde(default)]
    pub label: Option<String>,
    #[serde(default)]
    pub parent_session_id: Option<String>,
    #[serde(flatten)]
    pub measures: UsageMeasures,
}

/// `GET /api/usage` 的响应体。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct UsageResponse {
    #[serde(default)]
    pub range: UsageRange,
    /// 本次的维度（回显请求值）。
    #[serde(default)]
    pub group_by: String,
    /// 整个窗口的总量，含不可归因及被 `limit` 截断的用量。
    /// `origin` 维度的明细与总计共享读快照。
    #[serde(default)]
    pub totals: UsageMeasures,
    /// 按维度的行（`day` 稠密；`origin` 恰两行）。
    #[serde(default)]
    pub rows: Vec<UsageRow>,
    /// 行被 `limit` 截断了吗（只对排行类维度有意义）。
    #[serde(default)]
    pub truncated: bool,
}

impl UsageResponse {
    /// 键为 `key` 的那一行（`group_by=session` 时用来取「自身」那一行）。
    pub fn row(&self, key: &str) -> Option<&UsageRow> {
        self.rows.iter().find(|row| row.key == key)
    }
}

// ============================================================
// Session 更新端点 Request / Response
// ============================================================

/// POST /api/session/update 请求——统一 session 状态变更。
#[derive(Debug, Clone, Default, Serialize)]
pub struct UpdateSessionRequest {
    pub session_id: String,
    /// 切换模型（引用 `providers[].models` 的 id；未命中 → 400 含 available ids）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub thinking: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub yolo: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub workspace: Option<String>,
    /// 切换工具集（全量替换，ref 格式：`namespace.name` 或裸名）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tools: Option<Vec<String>>,
    /// 增量添加稳定选择中的工具引用（不覆盖并发更新）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tools_add: Option<Vec<String>>,
    /// 增量移除仍被选中的工具引用（不触碰目录或其他会话）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tools_remove: Option<Vec<String>>,
}

/// POST /api/session/update 响应。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UpdateSessionResponse {
    pub ok: bool,
}

/// POST /api/session/tag 请求——读取（add / remove 皆缺省）或原子增删标签。
#[derive(Debug, Clone, Serialize)]
pub struct TagSessionRequest {
    pub session_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub add: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub remove: Option<Vec<String>>,
}

/// POST /api/session/tag 响应——变更后的全量标签 + 实际增删。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TagSessionResponse {
    pub ok: bool,
    pub session_id: String,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default)]
    pub added: Vec<String>,
    #[serde(default)]
    pub removed: Vec<String>,
    /// 变更后的全量标签记录（键集 ⊆ tags）。
    #[serde(default)]
    pub tag_meta: HashMap<String, TagMeta>,
}

// ============================================================
// 系统级查询端点 Response
// ============================================================

/// 魔术命令元信息。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CommandInfo {
    pub name: String,
    #[serde(default)]
    pub aliases: Vec<String>,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub params: String,
}

/// GET /api/commands 响应——可用命令列表。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CommandsResponse {
    #[serde(default)]
    pub commands: Vec<CommandInfo>,
}

/// 模型的声明能力（镜像 `settings.ModelCapabilities`）。
///
/// 缺省即 text-only（安全默认——后端同样按"未声明 = 无视觉"处理）。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelCapabilities {
    #[serde(default)]
    pub vision: bool,
}

/// 单个模型的声明（镜像 `settings.ModelSpec` 的 API 投影）。
///
/// 字段即线格式：`id` 是全局唯一**引用词**（一切请求 / 协议引用它），`name` 是发给
/// 上游的调用名，`display_name` 可空（展示层回落 `name`）。
///
/// `display_name` / `description` / `capabilities` / `context_window_tokens` /
/// `keep_recent_tokens` 都可能在部分覆盖的响应里缺席，解码必须容忍——**缺省不影响
/// 任何一份数据行**。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelDetail {
    /// 全局唯一引用词（Apply / 匹配 / 上报一律用它）。
    pub id: String,
    /// 实际调用名（发给 provider API 的值）。
    pub name: String,
    /// 人类可读展示名（展示层专用；可能缺省或为空串）。
    #[serde(default)]
    pub display_name: Option<String>,
    #[serde(default)]
    pub description: Option<String>,
    /// 生效的上下文窗口 / 压缩后的保留区目标（token；触发点 = 窗口 − 它）——
    /// 模型声明是唯一配置来源。未声明 → `None`（客户端不替网关猜默认值）。
    #[serde(default)]
    pub context_window_tokens: Option<u64>,
    #[serde(default)]
    pub keep_recent_tokens: Option<u64>,
    #[serde(default, deserialize_with = "deserialize_capabilities")]
    pub capabilities: ModelCapabilities,
}

impl ModelDetail {
    /// 展示名：优先声明的 `display_name`（去空白后非空），缺省 / 空串 / 纯空白一律
    /// 回落调用名 `name`。
    ///
    /// 展示层专用——任何 Apply / 匹配 / 上报都必须使用 `id`（身份层）。
    pub fn display_label(&self) -> &str {
        self.display_name
            .as_deref()
            .filter(|label| !label.trim().is_empty())
            .unwrap_or(&self.name)
    }
}

/// `capabilities: null` 与缺省等价（安全默认：text-only）。
///
/// 缺键由字段级 `#[serde(default)]` 覆盖；显式 null 需要这一层，
/// 否则会直接抛"invalid type: null"，把整条 `/api/models` 响应打死。
fn deserialize_capabilities<'de, D>(deserializer: D) -> Result<ModelCapabilities, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Ok(Option::<ModelCapabilities>::deserialize(deserializer)?.unwrap_or_default())
}

/// 向量字段的宽容解码：`null` 与缺省等价（空表）。
///
/// 缺键由字段级 `#[serde(default)]` 覆盖；显式 null 需要这一层，否则会抛
/// "invalid type: null, expected a sequence" 把整条 `/api/models` 响应打死
/// （真实生产者不会发 null，但中间代理 / 测试替身可能）。
fn deserialize_vec_or_default<'de, D, T>(deserializer: D) -> Result<Vec<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: serde::Deserialize<'de>,
{
    Ok(Option::<Vec<T>>::deserialize(deserializer)?.unwrap_or_default())
}

/// 单个 provider 的模型目录（嵌套模型列表条目）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderModels {
    pub provider: String,
    #[serde(default, deserialize_with = "deserialize_vec_or_default")]
    pub models: Vec<ModelDetail>,
}

impl ProviderModels {
    /// 按 **id**（引用词）查找模型声明；目录未覆盖该 id 时返回 `None`。
    ///
    /// 单键查表：id 全局唯一，命中 / 未命中是二值判断，没有候选集合、没有优先级。
    pub fn find(&self, model_id: &str) -> Option<&ModelDetail> {
        self.models.iter().find(|detail| detail.id == model_id)
    }

    /// `model_id` 的展示名：命中声明则用 [`ModelDetail::display_label`]，未命中回落
    /// id 本身（调用方拿到的永远是「能显示的东西」）。
    ///
    /// 展示层专用——任何 Apply / 匹配 / 上报都必须使用 id（身份层）。
    pub fn label_for<'a>(&'a self, model_id: &'a str) -> &'a str {
        self.find(model_id)
            .map(|detail| detail.display_label())
            .unwrap_or(model_id)
    }
}

/// GET /api/models 响应——可用模型列表（按 provider 分组嵌套）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModelsResponse {
    #[serde(default)]
    pub providers: Vec<ProviderModels>,
}

/// GET /api/agents 响应——可用 agent 模板列表。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentsResponse {
    #[serde(default)]
    pub agents: Vec<String>,
    pub default_agent: String,
}

/// Caller-declared provenance for an explicit note.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MemoryOrigin {
    pub session_id: String,
    pub model_name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub workspace: Option<String>,
}

/// `POST /api/memory` request body.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MemoryCreateRequest {
    pub summary: String,
    pub content: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub origin: Option<MemoryOrigin>,
}

/// `POST /api/memory/list` request body and shared search options.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct MemoryListRequest {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sources: Option<Vec<MemorySource>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub workspace: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message_uuid: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub since: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub until: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub limit: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub offset: Option<i64>,
}

/// `POST /api/memory/search` request body.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MemorySearchRequest {
    pub text: String,
    #[serde(flatten)]
    pub browse: MemoryListRequest,
}

/// `PATCH /api/memory/{id}` request body. Supply at least one replacement field.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct MemoryUpdateRequest {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub content: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MemorySource {
    Explicit,
    Dream,
    Trace,
}

impl std::fmt::Display for MemorySource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Explicit => "explicit",
            Self::Dream => "dream",
            Self::Trace => "trace",
        })
    }
}

/// Public metadata shared by write receipts, hits and details.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MemoryReceipt {
    pub id: i64,
    pub source: MemorySource,
    /// Original timestamp if known, including historical timestamps without a zone.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ts: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub updated_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub workspace: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message_uuid: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct MemoryHit {
    #[serde(flatten)]
    pub receipt: MemoryReceipt,
    pub summary: String,
}

impl<'de> Deserialize<'de> for MemoryHit {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        struct WireHit {
            #[serde(flatten)]
            receipt: MemoryReceipt,
            summary: String,
            #[serde(rename = "content", default, deserialize_with = "reject_content")]
            _content: (),
        }

        fn reject_content<'de, D: serde::Deserializer<'de>>(_: D) -> Result<(), D::Error> {
            Err(serde::de::Error::custom("memory hits must omit content"))
        }

        let WireHit {
            receipt, summary, ..
        } = WireHit::deserialize(deserializer)?;
        Ok(Self { receipt, summary })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MemoryDetail {
    #[serde(flatten)]
    pub receipt: MemoryReceipt,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    pub content: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub segment: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub warnings: Option<Vec<String>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MemoryPage {
    pub items: Vec<MemoryHit>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_offset: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub warnings: Option<Vec<String>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MemoryDeleteResponse {
    pub id: i64,
}

/// 服务端返回的错误详情（HTTP 4xx/5xx 时反序列化）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ErrorResponse {
    pub error: String,
    pub detail: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub uuid: Option<String>,
}

// ============================================================
// 远程工具注册 — Request / Response
// ============================================================

/// 客户端注册远程工具时提交的 `httpapi.ToolParam` 字段。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolParam {
    pub name: String,
    #[serde(rename = "type")]
    pub param_type: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub description: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub required: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub items: Option<serde_json::Value>,
}

/// 远程工具规格（镜像 `httpapi.RemoteToolSpec`）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RemoteToolSpec {
    pub name: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub description: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub llm_name: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub params: Vec<ToolParam>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_schema: Option<serde_json::Value>,
}

/// POST /api/tools/register 请求体。
#[derive(Debug, Clone, Serialize)]
pub struct RegisterToolsRequest {
    /// Stable namespace. Omission uses the WS client ID.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub host_id: Option<String>,
    pub tools: Vec<RemoteToolSpec>,
}

/// POST /api/tools/register 响应。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RegisterToolsResponse {
    pub ok: bool,
    #[serde(default)]
    pub registered: Vec<String>,
}

// ============================================================
// 远程工具 WS 帧
// ============================================================

/// Decode original JSON before buffering a tool list or arguments as a `Value`.
/// Once a decoder rounds a number, reserializing that value cannot recover it.
pub fn parse_tool_json(raw: &str) -> serde_json::Result<serde_json::Value> {
    use serde::de::Error as _;
    crate::settings::parse_checked_json(raw, |token| {
        // serde_json's fast path can miss the nearest float. Use the standard
        // parser only when its serialized decimal equals the original value.
        let number = serde_json::Number::from_f64(token.parse().ok()?)?;
        crate::settings::same_decimal(token, &number.to_string())
            .then_some(serde_json::Value::Number(number))
    }).map_err(|_| {
        serde_json::Error::custom(
            "lossless tool JSON decoding failed. Check JSON syntax, numeric precision and reserved keys",
        )
    })
}

fn deserialize_tool_object<'de, D: serde::Deserializer<'de>>(
    decoder: D,
) -> Result<serde_json::Value, D::Error> {
    let raw = Box::<serde_json::value::RawValue>::deserialize(decoder)?;
    let value = parse_tool_json(raw.get()).map_err(serde::de::Error::custom)?;
    if !value.is_object() {
        return Err(serde::de::Error::custom("expected a tool JSON object"));
    }
    Ok(value)
}

/// Decode the original WebSocket text to check tool arguments before rounding.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WsToolCallRequest {
    #[serde(rename = "type")]
    pub frame_type: String,
    pub call_id: String,
    pub name: String,
    #[serde(default, deserialize_with = "deserialize_tool_object")]
    pub arguments: serde_json::Value,
}

/// Stop the task for this RPC if it is still running.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WsToolCallCancel {
    #[serde(rename = "type")]
    pub frame_type: String,
    pub call_id: String,
}

/// An image supplied by a tool host. `data` is standard padded base64 without a URL prefix.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ToolImage {
    pub mime: String,
    pub data: String,
}

/// tool host → Gateway 的工具调用结果帧。
#[derive(Debug, Clone, Serialize)]
pub struct WsToolCallResult {
    #[serde(rename = "type")]
    pub frame_type: String,
    pub call_id: String,
    pub result: String,
    pub is_error: bool,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub media: Vec<ToolImage>,
}

impl WsToolCallResult {
    pub fn success(call_id: &str, result: String) -> Self {
        Self {
            frame_type: "tool_call_result".to_owned(),
            call_id: call_id.to_owned(),
            result,
            media: Vec::new(),
            is_error: false,
        }
    }

    pub fn error(call_id: &str, result: String) -> Self {
        Self {
            frame_type: "tool_call_result".to_owned(),
            call_id: call_id.to_owned(),
            result,
            media: Vec::new(),
            is_error: true,
        }
    }

    pub fn with_media(mut self, images: Vec<ToolImage>) -> Self {
        self.media = images;
        self
    }

    /// The gateway accepts a single unchunked RPC. Return a small error on overflow
    /// so a large result cannot disconnect unrelated calls on the same host.
    pub fn to_ws_text(&self) -> serde_json::Result<String> {
        const MAX_IMAGES: usize = 8;
        const MAX_MEDIA_MIB: usize = 8;
        const MAX_FRAME_BYTES: usize = 16 * 1024 * 1024;

        // Count six bits per non-padding character, rounding down per image.
        // The gateway validates the base64 alphabet, padding and image format.
        let decoded_bytes =
            |image: &ToolImage| image.data.trim_end_matches('=').len().saturating_mul(3) / 4;
        let reason = if self.media.len() > MAX_IMAGES
            || self.media.iter().map(decoded_bytes).sum::<usize>() > MAX_MEDIA_MIB * 1024 * 1024
        {
            format!(
                "invalid remote tool output (expected text and up to {MAX_IMAGES} images, {MAX_MEDIA_MIB} MiB total)"
            )
        } else {
            let text = serde_json::to_string(self)?;
            if text.len() <= MAX_FRAME_BYTES {
                return Ok(text);
            }
            format!("remote tool result exceeds the {MAX_FRAME_BYTES} byte WebSocket limit")
        };
        tracing::warn!("{reason}");
        serde_json::to_string(&Self::error(&self.call_id, reason))
    }
}

// ============================================================
// Tools list — GET /api/tools
// ============================================================

/// One entry in the `tools` array returned by `GET /api/tools`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolInfo {
    #[serde(rename = "ref")]
    pub ref_field: String,
    #[serde(default)]
    pub namespace: String,
    pub name: String,
    pub llm_name: String,
    #[serde(default)]
    pub description: String,
}

/// GET /api/tools response — all registered tools (built-in + remote).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolsListResponse {
    #[serde(default)]
    pub tools: Vec<ToolInfo>,
}

// Settings — GET /api/settings/{schema,get,status} · POST /api/settings/set
// 设置协议中的未知枚举字符串保留为 `Unknown(String)`，结构体忽略多余字段。
// `values`、`document` 和 `default` 承载 JSON 值，编辑前另做无损检查。

/// 生成一个「wire 字符串枚举 + 未知值兜底」类型。
///
/// `SettingKind` / `ApplyScope` / `SecretPresence` 三个枚举的样板逐字相同：已知拼写 → 变体，
/// 其余原样收进 `Unknown(String)`。手写三遍是同构代码，这里收口一次。
///
/// 未知值必须能解码：`#[serde(other)]` 只支持内部/邻接标签的 enum（这三个是外部标签的字符串
/// enum，写了编译不过），fallback 到固定 unit 变体则会丢掉"网关到底说了什么"这个信息。
/// `as_str()` 是唯一的 wire 拼写来源，`Serialize` 与 `Deserialize` 因此严格对称。
macro_rules! wire_enum {
    (
        $(#[$meta:meta])*
        pub enum $name:ident {
            $(
                $(#[$variant_meta:meta])*
                $variant:ident => $wire:literal,
            )*
        }
    ) => {
        $(#[$meta])*
        #[derive(Debug, Clone, PartialEq, Eq)]
        pub enum $name {
            $(
                $(#[$variant_meta])*
                $variant,
            )*
            /// 未知值（来自更新的网关）：原始 wire 拼写原样保留，反序列化永不失败。
            Unknown(String),
        }

        impl $name {
            /// wire 上的拼写（`Unknown` 返回原样保留的字符串）。
            pub fn as_str(&self) -> &str {
                match self {
                    $(Self::$variant => $wire,)*
                    Self::Unknown(raw) => raw.as_str(),
                }
            }

            /// 已知拼写 → 变体；其余进 `Unknown`。
            fn from_wire(raw: &str) -> Self {
                match raw {
                    $($wire => Self::$variant,)*
                    other => Self::Unknown(other.to_owned()),
                }
            }
        }

        impl Serialize for $name {
            fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                serializer.serialize_str(self.as_str())
            }
        }

        impl<'de> Deserialize<'de> for $name {
            fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                Ok(Self::from_wire(&String::deserialize(deserializer)?))
            }
        }
    };
}

wire_enum! {
    /// 配置项的取值类型，对应 `settings.SettingNode.Kind`。
    ///
    /// 决定面板用什么编辑器、树怎么下钻（`object` / `list` 是结构节点）。
    pub enum SettingKind {
        /// 字符串
        Str => "str",
        /// 整数
        Int => "int",
        /// 浮点数
        Float => "float",
        /// 布尔（面板里 Enter/Space 直接切换）
        Bool => "bool",
        /// 枚举（取值集在 `choices`）
        Enum => "enum",
        /// 密文（只写不回显，只下发末 4 位 hint）
        Secret => "secret",
        /// freeform map（面板里用单行 JSON 编辑器）
        Map => "map",
        /// 对象（下钻 `children`）
        Object => "object",
        /// 列表（下钻 `element`，或 union 元素的 `variants`）
        List => "list",
    }
}

wire_enum! {
    /// 生效域。网关值来自 `settings.SettingNode.Apply`，TUI 自身的配置另有启动生效域。
    pub enum ApplyScope {
        /// 保存即热重载生效
        Hot => "hot",
        /// 新建会话生效；进行中的会话保持自己的状态
        NextSession => "next_session",
        /// 下次启动 TUI 时生效（本地 Interface 配置）。
        NextTuiStart => "next_tui_start",
        /// 进程级，必须重启网关
        Restart => "restart",
        /// 派生值 / env 覆盖 / 只读事实，面板不可编辑
        Readonly => "readonly",
    }
}

impl Default for ApplyScope {
    /// 缺少 `apply` 时客户端默认按热重载处理。
    fn default() -> Self {
        Self::Hot
    }
}

wire_enum! {
    /// 密文在磁盘上的三态（镜像协议）。前端据此渲染 `•••••••• ab12` / `(empty)` / `(not set)`。
    pub enum SecretPresence {
        /// 键在文档里且值非空
        Set => "set",
        /// 键在文档里但是空串（用户显式清空过）
        Empty => "empty",
        /// 键不在文档里（未设置 / 用默认）
        Absent => "absent",
    }
}

/// 枚举值与说明（镜像 `settings.SettingChoice`）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SettingChoice {
    pub value: String,
    /// 该选项的含义；未声明时为 `None`。
    #[serde(default)]
    pub doc: Option<String>,
}

/// 设置目录中的树节点（镜像 `settings.SettingNode`）。
///
/// `path` 是规范地址（规范路径文法）：catalog 里用 `[]` 表示元素模板
/// （`providers[].models[].id`），文档 / problems / changed 里用具体下标
/// （`providers[0].models[2].id`）。寻址见 [`SettingNode::node_at`]。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SettingNode {
    // ── 身份 ──
    /// 字段名；列表元素模板的 key 恒为 `[]`。
    pub key: String,
    /// 规范地址（见类型文档）。
    pub path: String,
    /// 人类标签（缺省 = key；展示一律走 [`SettingNode::display_label`]）。
    pub title: String,
    /// 一行摘要（面板行内提示 + YAML 行上注释）。
    pub doc: String,
    /// 详解（按行切分；面板详情栏 + YAML 块注释）。
    #[serde(default)]
    pub notes: Vec<String>,
    /// 示例值（详情栏 + YAML 注释）。
    #[serde(default)]
    pub example: Option<String>,
    /// 同级排序（= 声明序）。
    #[serde(default)]
    pub order: i64,

    // ── 类型与约束 ──
    /// 取值类型；未知值见 [`SettingKind::Unknown`]。
    pub kind: SettingKind,
    /// 网关是否要求显式提供该字段。
    #[serde(default)]
    pub required: bool,
    /// 是否允许将该字段设为 JSON null。
    #[serde(default)]
    pub nullable: bool,
    /// 标量默认值；结构节点（object / list / map）为 `null`——结构由
    /// `children` / `element` / `variants` 表达。是否声明过默认值看 `has_default`。
    #[serde(default)]
    pub default: Option<serde_json::Value>,
    #[serde(default)]
    pub has_default: bool,
    /// 下界，配合 `exclusive_min` 区分开闭区间。
    #[serde(default)]
    pub min: Option<f64>,
    /// 上界，配合 `exclusive_max` 区分开闭区间。
    #[serde(default)]
    pub max: Option<f64>,
    #[serde(default)]
    pub exclusive_min: bool,
    #[serde(default)]
    pub exclusive_max: bool,
    /// 字符串最小长度。
    #[serde(default)]
    pub min_length: Option<i64>,
    /// 字符串校验正则，由网关用 Go `regexp` 匹配。
    #[serde(default)]
    pub pattern: Option<String>,
    /// 枚举取值集（`kind == enum`），取值和说明来自声明的 `choices`。
    #[serde(default)]
    pub choices: Vec<SettingChoice>,
    /// 列表最小长度（"不得为空" = `min_items: 1`）。
    #[serde(default)]
    pub min_items: Option<i64>,
    #[serde(default)]
    pub max_items: Option<i64>,

    // ── 语义 ──
    /// 密文：只写不回显，读侧只下发末 4 位 hint。
    #[serde(default)]
    pub secret: bool,
    /// 生效域（缺省 = `hot`，见 [`ApplyScope::default`]）。
    #[serde(default)]
    pub apply: ApplyScope,
    /// 面板可编辑（`false` = 灰显只读）。
    #[serde(default = "default_true")]
    pub editable: bool,

    // ── 分组 ──
    /// 顶层分组名（面板按它分组，顺序 = 声明序）；`None` = 不分组。
    #[serde(default)]
    pub section: Option<String>,
    /// 分组说明（面板左栏锚点的说明；不进 config.yaml）。
    #[serde(default)]
    pub section_doc: Option<String>,

    // ── 结构 ──
    /// 子节点（`kind == object`）。
    #[serde(default)]
    pub children: Vec<SettingNode>,
    /// 单一列表元素或有类型的 map 值模板。具体 map 键通过 [`Self::node_at`] 定位到该模板。
    #[serde(default)]
    pub element: Option<Box<SettingNode>>,
    /// 元素形态（`kind == list` 且元素是 **union**，如 `list[A | B]`）：
    /// 面板的"新增一项"据此给用户两个选择。与 `element` 互斥。
    #[serde(default)]
    pub variants: Option<Vec<SettingNode>>,
    /// 列表项的标题行取哪几个子字段（`["name", "protocol", "base_url"]`）；
    /// 缺省空 ⇒ 前端回落"第一个标量子字段"。
    #[serde(default)]
    pub summary_fields: Vec<String>,

    // ── 渲染增强 ──
    /// 值的展示提示：`"color"` = 选择项视图渲染色块（Interface 根专用；后端恒为 `null`）。
    #[serde(default)]
    pub value_hint: Option<String>,
}

/// `bool` 字段的缺省为 `true`（协议里的 `editable: bool = True`）。
fn default_true() -> bool {
    true
}

/// 设置路径的一步。方括号选择器跟在所属字段的 [`PathStep::Key`] 之后。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PathStep {
    /// `name`
    Key(String),
    /// `name[i]` 的具体列表下标。
    Index(usize),
    /// `name[]` 的列表元素或 map 值模板。
    Element,
    /// `name["dev.one"]` 的具体 map 键，按 JSON 字符串解码。
    MapKey(String),
}

impl SettingNode {
    /// 按设置路径查目录节点。可带根名前缀，空路径返回自身。
    ///
    /// map 的点式键、引号键和 `[]` 都定位到值模板。列表的 `[i]` 和 `[]` 定位到
    /// 单一元素模板。目录没有文档值，遇到 union 元素时返回 `None`。
    pub fn node_at(&self, path: &str) -> Option<&SettingNode> {
        let steps = parse_path(path)?;
        let mut node = self;
        for step in self.strip_root_prefix(&steps) {
            node = node.path_child(step, None)?;
        }
        Some(node)
    }

    /// 沿一步路径查目录。`value` 是具体列表元素的文档值，用于选择 union 形态。
    pub fn path_child(
        &self,
        step: &PathStep,
        value: Option<&serde_json::Value>,
    ) -> Option<&SettingNode> {
        match (&self.kind, step) {
            (SettingKind::Map, PathStep::Key(_) | PathStep::MapKey(_) | PathStep::Element)
            | (SettingKind::List, PathStep::Element) => self.element.as_deref(),
            (SettingKind::List, PathStep::Index(_)) => self
                .element
                .as_deref()
                .or_else(|| self.select_variant(value?)),
            (_, PathStep::Key(name)) => self.child(name),
            _ => None,
        }
    }

    /// 根名是可选的路径前缀：首段等于本节点的 `key`、且没有同名子节点时吃掉它。
    ///
    /// [`Self::node_at`] 与 `wing config` 的路径规范化共用这一条判据——各判一半会让
    /// "目录寻址认这个前缀、文档操作不认"重现。
    pub fn strip_root_prefix<'a>(&self, steps: &'a [PathStep]) -> &'a [PathStep] {
        match steps {
            [PathStep::Key(first), rest @ ..]
                if !first.is_empty() && first == &self.key && self.child(first).is_none() =>
            {
                rest
            }
            all => all,
        }
    }

    /// `variants`（union 元素）列表按**文档实际值**选形态：取声明序里第一个 JSON 形状与
    /// `kind` 相符的 variant。
    ///
    /// union 元素列表按文档实际值选形态。非 variants 列表 / 没有形状相符的
    /// variant（含未知 kind）→ `None`。
    pub fn select_variant<'a>(&'a self, value: &serde_json::Value) -> Option<&'a SettingNode> {
        self.variants
            .as_deref()?
            .iter()
            .find(|variant| variant.accepts_json_shape(value))
    }

    /// `kind` 与 JSON 形状是否相符（未知 kind 一律不符——形态未知就选不出编辑器）。
    fn accepts_json_shape(&self, value: &serde_json::Value) -> bool {
        match self.kind {
            SettingKind::Str | SettingKind::Enum | SettingKind::Secret => value.is_string(),
            SettingKind::Int => value.as_i64().is_some() || value.as_u64().is_some(),
            SettingKind::Float => value.is_number(),
            SettingKind::Bool => value.is_boolean(),
            SettingKind::Map | SettingKind::Object => value.is_object(),
            SettingKind::List => value.is_array(),
            SettingKind::Unknown(_) => false,
        }
    }

    /// 深度优先（声明序）产出全部叶子：**不能再下钻**的节点。
    ///
    /// 下钻规则：`element` → 下钻它；`variants` → 逐个展开（同一模板路径可能出现多次）；
    /// `children` 非空 → 下钻它们；否则自己就是叶子（"空 object"与"没声明元素形态的 list"
    /// 这种退化节点没有可下钻的东西）。
    pub fn leaves(&self) -> impl Iterator<Item = &SettingNode> {
        let mut out = Vec::new();
        self.collect_leaves(&mut out);
        out.into_iter()
    }

    /// 递归收集叶子（深度优先、声明序）。
    fn collect_leaves<'a>(&'a self, out: &mut Vec<&'a SettingNode>) {
        if let Some(element) = self.element.as_deref() {
            element.collect_leaves(out);
            return;
        }
        if let Some(variants) = self.variants.as_deref() {
            for variant in variants {
                variant.collect_leaves(out);
            }
            return;
        }
        if !self.children.is_empty() {
            for child in &self.children {
                child.collect_leaves(out);
            }
            return;
        }
        out.push(self);
    }

    /// 结构节点（可展开 / 折叠：`object` / `list`）。
    ///
    /// 回答的是**声明层形态**，不是"这棵树里有没有东西"——未知 kind 即使带了 `children`
    /// 也返回 `false`（形态未知时前端只读展示原始值）；扁平化该不该产生子行由前端看
    /// `children` / `element` / `variants` 决定。
    pub fn is_structural(&self) -> bool {
        matches!(self.kind, SettingKind::Object | SettingKind::List)
    }

    /// Resolve the public scalar default, including a declared JSON null.
    pub fn display_default(&self) -> Option<&serde_json::Value> {
        if !self.has_default || self.secret {
            return None;
        }
        self.default.as_ref().or_else(|| {
            (self.nullable
                && matches!(
                    self.kind,
                    SettingKind::Bool
                        | SettingKind::Int
                        | SettingKind::Float
                        | SettingKind::Str
                        | SettingKind::Enum
                ))
            .then_some(&serde_json::Value::Null)
        })
    }

    /// 展示标签：`title` 非空白时用它，否则回落 `key`（空 title 不该渲染成空白行）。
    pub fn display_label(&self) -> &str {
        if self.title.trim().is_empty() {
            &self.key
        } else {
            &self.title
        }
    }

    /// 直接子节点查找（按 `key` 匹配）。
    fn child(&self, key: &str) -> Option<&SettingNode> {
        self.children.iter().find(|child| child.key == key)
    }
}

/// 解析设置路径。路径为空时得到根，非法路径返回 `None`。
///
/// 字段名用点连接。字段可带一个选择器 `[i]`、`[]` 或 `["key"]`，分别表示列表下标、
/// 元素模板或具体 map 键。引号内按 JSON 解码，键中的点不分段。
pub fn parse_path(path: &str) -> Option<Vec<PathStep>> {
    let mut remaining = path;
    let mut steps = Vec::new();
    while !remaining.is_empty() {
        let name_end = remaining.find(['.', '[']).unwrap_or(remaining.len());
        let (name, tail) = remaining.split_at(name_end);
        if !is_path_name(name) {
            return None;
        }
        steps.push(PathStep::Key(name.to_owned()));
        remaining = tail;

        if let Some(subscript) = remaining.strip_prefix('[') {
            if subscript.starts_with('"') {
                let mut key = serde_json::Deserializer::from_str(subscript).into_iter::<String>();
                steps.push(PathStep::MapKey(key.next()?.ok()?));
                remaining = subscript[key.byte_offset()..].strip_prefix(']')?;
            } else {
                let (index, tail) = subscript.split_once(']')?;
                let step = if index.is_empty() {
                    PathStep::Element
                } else if index.bytes().all(|byte| byte.is_ascii_digit()) {
                    PathStep::Index(index.parse().ok()?)
                } else {
                    return None;
                };
                steps.push(step);
                remaining = tail;
            }
        }

        if !remaining.is_empty() {
            remaining = remaining.strip_prefix('.')?;
            if remaining.is_empty() {
                return None;
            }
        }
    }
    Some(steps)
}

/// `name := [A-Za-z_][A-Za-z0-9_]*`（文法）。
fn is_path_name(name: &str) -> bool {
    let mut chars = name.chars();
    match chars.next() {
        Some(first) if first.is_ascii_alphabetic() || first == '_' => {}
        _ => return false,
    }
    chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// 一个业务分组（镜像 `settings.SettingGroup`）。
///
/// 分组在 `gateway/internal/settings/declarations.json` 中统一声明。设置面板左列的锚点、
/// `wing config list` 的分组头都读它，前端不许硬编码组名 / 顺序 / 成员。
/// `members` 是 `Config` 的顶层键名（= catalog root 直接子节点的 `key`），
/// 每个顶层键恰好属于一个组。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SettingGroup {
    /// 稳定标识（改名 / 调序都不该改它）。
    pub id: String,
    /// 显示名（面板锚点 / YAML 分隔行 / CLI 分组头）。
    pub title: String,
    /// 一行说明。
    #[serde(default)]
    pub doc: String,
    /// 成员 = 顶层键名。
    #[serde(default)]
    pub members: Vec<String>,
}

/// GET /api/settings/schema 响应——设置目录（catalog 树）+ 业务分组 + 版本 + 文件位置。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SettingsSchemaResponse {
    /// 网关版本（前端可据此提示"网关比面板新"）。
    pub version: String,
    /// `Config` 的节点（catalog 的根）。
    pub root: SettingNode,
    /// config.yaml 的绝对路径（面板标题栏展示）。
    pub config_path: String,
    /// 业务分组（顺序即界面顺序；TUI 设置面板左栏锚点的唯一来源）。
    ///
    /// 必填：后端恒声明（空表表示「没有分组」）。缺键是协议错误，不当作「没有分组」。
    pub groups: Vec<SettingGroup>,
}

/// 一条配置问题（镜像 `settings.Problem`）。
///
/// `kind` 保持字符串以容忍未知种类。设置编辑器会结合字段类型识别可修复的 `invalid_value`。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SettingProblem {
    /// 规范路径（含具体下标）；`None` = 文档级问题（如 YAML 语法错，无法定位到单个字段）。
    #[serde(default)]
    pub path: Option<String>,
    pub kind: String,
    /// 网关提供的可读诊断。
    pub message: String,
    /// 可操作建议（"给其中一个声明显式 id"）。
    #[serde(default)]
    pub hint: Option<String>,
}

/// 单个密文字段的状态（只写不回显：真实值不出网关）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SecretState {
    pub state: SecretPresence,
    /// 值长度 ≥ 8 时的末 4 位；否则 `None`（短密钥不给 hint，避免泄露比例过高）。
    #[serde(default)]
    pub hint: Option<String>,
}

/// GET /api/settings/get 响应——稀疏文档 + 指纹 + 密文状态 + 问题。
///
/// `values` 里的密文叶子恒为 `null`；**前端必须原样回传 `null`**（`null` = 保留磁盘现值，
/// 丢键 = 清空密钥 = 用户下次调用 401）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SettingsGetResponse {
    /// 与指纹同次读取的原始文件是否逐字节等于网关初始模板。
    pub initial_template: bool,
    /// 稀疏文档（只有用户显式写下的键；密文叶子 = `null`）。
    pub values: serde_json::Value,
    /// 密文状态表，键 = 规范路径（`providers[0].api_key`）。
    #[serde(default)]
    pub secrets: HashMap<String, SecretState>,
    /// 磁盘文件的 sha256 指纹（乐观并发的唯一凭据；文件不存在 = `"absent"`）。
    pub fingerprint: String,
    #[serde(default)]
    pub problems: Vec<SettingProblem>,
    /// 网关此刻是否处于 setup mode（降级启动）。
    #[serde(default)]
    pub setup_mode: bool,
    pub config_path: String,
}

/// GET /api/settings/status 响应——启动路径上的最便宜预检。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SettingsStatusResponse {
    /// 当前配置是否可加载（`false` ⇒ 网关处于 setup mode）。
    pub valid: bool,
    pub setup_mode: bool,
    #[serde(default)]
    pub problems: Vec<SettingProblem>,
    #[serde(default)]
    pub fingerprint: Option<String>,
}

/// POST /api/settings/set 请求——全文档替换 + 乐观并发指纹。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SettingsSetRequest {
    /// 保存基线指纹。`None` ⇒ **不做并发检查**（CLI `--force` 的路径）。
    ///
    /// 客户端将 `None` 显式序列化成 `"base": null`，网关也接受省略该键。
    pub base: Option<String>,
    /// 稀疏文档（密文三态：`null` = 保留现值 / 字符串 = 设为该值 / 缺键 = 不被覆盖）。
    pub document: serde_json::Value,
}

/// POST /api/settings/set 响应——保存回执。
///
/// **校验失败不是 HTTP 4xx**：请求本身合法，是用户填的内容不合法，所以走
/// `HTTP 200 + ok=false + problems`。HTTP 错误码只留给协议级失败
/// （409 指纹不匹配 / 401·403 鉴权 / 500 写盘失败）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SettingsSetResponse {
    pub ok: bool,
    /// 落盘后的新指纹（`ok=false` 时是磁盘当前指纹）。
    pub fingerprint: String,
    #[serde(default)]
    pub problems: Vec<SettingProblem>,
    /// 相对保存前的变更路径（规范路径，含具体下标）。
    #[serde(default)]
    pub changed: Vec<String>,
    /// 变更里生效域为 `restart` 的路径（回执据此提示"需重启网关"）。
    #[serde(default)]
    pub restart_required: Vec<String>,
    /// 热重载逐项结果（复用 `/api/system/reload` 的形状）。
    #[serde(default)]
    pub reload: Option<ReloadResponse>,
    /// 这次保存是否让网关从 setup mode 就地转入正常模式。
    #[serde(default)]
    pub setup_mode_exited: bool,
    /// 备份文件路径（保存前复制的 `.bak`）；没有旧文件时为 `None`。
    #[serde(default)]
    pub backup_path: Option<String>,
    /// 保存过程中**必须告知用户**的非致命说明（当前文件无法解析时，
    /// 密文无从回填 —— 回执里要说明"旧密钥没有保留，请重新填写"）。必填：空表 =
    /// 没有说明（一切正常）。
    pub warnings: Vec<String>,
}

// ============================================================
// Wake（`/api/wake/*`）—— 唤醒触发器
// ============================================================

/// `POST /api/wake/create` 请求。
///
/// `kind=session` 由 `source_session_id` 的事件驱动（`on_events` 缺省 `done,ask`）；
/// `kind=timer` 由 `spec` 驱动（`in:30m` / `at:<local iso>` / `every:30m` / `daily:07:00`），
/// `prompt` 必填。校验失败由网关回 400 / 404。
#[derive(Debug, Clone, Serialize)]
pub struct WakeCreateRequest {
    /// `session` | `timer`。
    pub kind: String,
    pub target_session_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_session_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub on_events: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub spec: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prompt: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub times: Option<i64>,
    /// 指向自己的登记的防环（仅 `kind=session` 合法）：`Some(true)` = `wing run`
    /// 目标为调用者自身（缺省 notify 或 `--notify-to` 点名自己），会闭环时网关回
    /// 409 `wake_cycle`。指向别的会话置 `None`。网关在 `gateway/internal/wake/store.go`
    /// 的 `rejectCycle` 中执行防环检查。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cycle_guard: Option<bool>,
}

/// 一条唤醒触发器的快照（时间字段是网关本地 naive ISO 字符串）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WakeInfo {
    pub id: i64,
    pub kind: String,
    pub target_session_id: String,
    #[serde(default)]
    pub source_session_id: Option<String>,
    #[serde(default)]
    pub on_events: String,
    #[serde(default)]
    pub spec: Option<String>,
    #[serde(default)]
    pub prompt: Option<String>,
    #[serde(default)]
    pub state: String,
    #[serde(default)]
    pub fire_count: i64,
    #[serde(default)]
    pub last_fire_at: Option<String>,
    #[serde(default)]
    pub last_error: Option<String>,
    #[serde(default)]
    pub created_at: Option<String>,
    #[serde(default)]
    pub next_fire_at: Option<String>,
}

/// `POST /api/wake/create` 响应。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WakeCreateResponse {
    pub wake: WakeInfo,
    /// `true` = 本次新建了一行；`false` = 命中同源 active 订阅，本次只是刷新。
    ///
    /// 缺省 `true`（插入即新建行）：补偿取消只允许撤掉 `created=true` 的那条，
    /// 撤一条刷新过的订阅会销毁用户显式建立的状态。
    #[serde(default = "default_true")]
    pub created: bool,
}

/// `GET /api/wake/list` 响应（`?all=true` 含已终结的）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WakeListResponse {
    #[serde(default)]
    pub wakes: Vec<WakeInfo>,
}

/// `POST /api/wake/cancel` 请求。
#[derive(Debug, Clone, Serialize)]
pub struct WakeCancelRequest {
    pub id: i64,
}

/// `POST /api/wake/cancel` 响应（`canceled=false` = 本来就已终结，幂等 no-op）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WakeCancelResponse {
    #[serde(default)]
    pub ok: bool,
    #[serde(default)]
    pub canceled: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn v010_draft_vectors_cover_nullable_agent_and_template_fields() {
        use serde_json::Value;
        let fixture: Value = serde_json::from_str(include_str!(
            "../tests/fixtures/v010/draft_requests_v2.json"
        ))
        .unwrap();
        let mut preview: Value = serde_json::from_str(include_str!(
            "../tests/fixtures/v010/resolved_agent_v2.json"
        ))
        .unwrap();
        assert_eq!(preview.as_object().unwrap().len(), 16);
        let baseline: ResolvedAgent = serde_json::from_value(preview.clone()).unwrap();
        assert!(baseline.thinking);
        assert_eq!(serde_json::to_value(baseline).unwrap(), preview);
        preview
            .as_object_mut()
            .unwrap()
            .extend(fixture["resolved_override"].as_object().unwrap().clone());
        let resolved: ResolvedAgent = serde_json::from_value(preview.clone()).unwrap();
        assert!(!resolved.thinking);
        assert_eq!(resolved.model_id, None);
        assert_eq!(resolved.reasoning_effort, None);
        assert_eq!(serde_json::to_value(&resolved).unwrap(), preview);
        let mut wire_info = preview;
        wire_info
            .as_object_mut()
            .unwrap()
            .extend(fixture["session_info"].as_object().unwrap().clone());
        wire_info["tool_refs"] = serde_json::json!([]);
        let info: SessionInfoResponse = serde_json::from_value(wire_info).unwrap();
        assert_eq!(info.template_name, None);
        assert_eq!(info.thinking, resolved.thinking);
        assert_eq!(info.keep_recent_tokens, resolved.keep_recent_tokens);
        assert_eq!(info.skills, resolved.skills);
        assert_eq!(info.rules, resolved.rules);
    }

    #[test]
    fn compact_request_omits_none_instruction() {
        let req = CompactRequest {
            session_id: "s1".into(),
            instruction: None,
        };
        let json = serde_json::to_value(&req).unwrap();
        assert_eq!(json["session_id"], "s1");
        assert!(
            json.get("instruction").is_none(),
            "None instruction must be omitted, got {json}"
        );
    }

    /// aside 请求体：`request_id` 为 `None` 时**省略键**（让网关生成），`Some` 时原样发出。
    #[test]
    fn aside_request_omits_none_request_id() {
        let req = AsideRequest {
            session_id: "s1".into(),
            content: "why is the build broken?".into(),
            request_id: None,
        };
        let json = serde_json::to_value(&req).unwrap();
        assert_eq!(json["session_id"], "s1");
        assert_eq!(json["content"], "why is the build broken?");
        assert!(
            json.get("request_id").is_none(),
            "None request_id must be omitted, got {json}"
        );

        let req = AsideRequest {
            request_id: Some("wing_abc".into()),
            ..req
        };
        assert_eq!(
            serde_json::to_value(&req).unwrap()["request_id"],
            "wing_abc"
        );
    }

    /// aside 响应：全字段解码 + 缺省字段（`usage` / `cache_*` / `stop_reason` 缺席）
    /// 按下限降级——事件漏帧时的兜底路径不许因为少一个可空字段就整条丢弃。
    #[test]
    fn aside_response_decodes_full_and_minimal_bodies() {
        let full = r#"{
            "ok": true,
            "request_id": "req-aside-1",
            "content": "because the fixture is stale",
            "stop_reason": "end_turn",
            "tools_ignored": ["Bash"],
            "usage": {"prompt_tokens": 1200, "completion_tokens": 80, "cached_tokens": 1000},
            "cache_expected_tokens": 1000,
            "cache_verdict": "hit",
            "duration_ms": 1234
        }"#;
        let resp: AsideResponse = serde_json::from_str(full).unwrap();
        assert!(resp.ok);
        assert_eq!(resp.request_id, "req-aside-1");
        assert_eq!(resp.content, "because the fixture is stale");
        assert_eq!(resp.stop_reason.as_deref(), Some("end_turn"));
        assert_eq!(resp.tools_ignored, vec!["Bash"]);
        assert_eq!(resp.usage.prompt_tokens, 1200);
        assert_eq!(resp.usage.completion_tokens, 80);
        assert_eq!(resp.usage.cached_tokens, 1000);
        assert_eq!(resp.cache_expected_tokens, Some(1000));
        assert_eq!(resp.cache_verdict, "hit");
        assert_eq!(resp.duration_ms, 1234);

        let minimal = r#"{"ok": true, "request_id": "req-aside-2", "content": ""}"#;
        let resp: AsideResponse = serde_json::from_str(minimal).unwrap();
        assert!(resp.content.is_empty());
        assert_eq!(resp.stop_reason, None);
        assert!(resp.tools_ignored.is_empty());
        assert_eq!(resp.usage, AsideUsage::default());
        assert_eq!(resp.cache_expected_tokens, None);
        assert!(resp.cache_verdict.is_empty());
        assert_eq!(resp.duration_ms, 0);
    }

    #[test]
    fn compact_request_serializes_instruction() {
        let req = CompactRequest {
            session_id: "s1".into(),
            instruction: Some("keep architecture decisions".into()),
        };
        let json = serde_json::to_value(&req).unwrap();
        assert_eq!(json["instruction"], "keep architecture decisions");
    }

    /// `backend` 是必填：创建响应恒说明会话落在哪（`file` / `memory`）。
    #[test]
    fn create_session_response_requires_backend() {
        let frame = r#"{"session_id":"s1","template_name":"default","workspace":null,
                       "backend":"file"}"#;
        let resp: CreateSessionResponse = serde_json::from_str(frame).unwrap();
        assert_eq!(resp.backend, "file");

        let missing = r#"{"session_id":"s1","template_name":"default"}"#;
        assert!(serde_json::from_str::<CreateSessionResponse>(missing).is_err());
    }

    #[test]
    fn agent_info_model_id_optional() {
        // A response without model_id / provider_name / model_display_name → None.
        let minimal = r#"{
            "model_name": "gpt-4",
            "system_prompt": null,
            "tools": [],
            "skills": [],
            "rules": [],
            "workspace": null
        }"#;
        let info: AgentInfo = serde_json::from_str(minimal).unwrap();
        assert_eq!(info.model_id, None);
        assert_eq!(info.provider_name, None);
        assert_eq!(info.model_display_name, None);

        // Round trip keeps the fields.
        let info = AgentInfo {
            model_name: "gpt-4".into(),
            model_id: Some("fancy-gpt".into()),
            system_prompt: None,
            tools: vec![],
            skills: vec![],
            rules: vec![],
            workspace: None,
            provider_name: Some("alt".into()),
            model_display_name: Some("Fancy Flash".into()),
        };
        let back: AgentInfo = serde_json::from_str(&serde_json::to_string(&info).unwrap()).unwrap();
        assert_eq!(back.model_id.as_deref(), Some("fancy-gpt"));
        assert_eq!(back.provider_name.as_deref(), Some("alt"));
        assert_eq!(back.model_display_name.as_deref(), Some("Fancy Flash"));
    }

    #[test]
    fn usage_arithmetic_saturates_at_counter_bounds() {
        let totals = UsageMeasures {
            prompt_tokens: i64::MAX,
            completion_tokens: 1,
            llm_time_ms: i64::MAX,
            tool_time_ms: 1,
            cached_tokens: i64::MIN,
            ..Default::default()
        };
        assert_eq!(totals.tokens(), i64::MAX);
        assert_eq!(totals.work_time_ms(), i64::MAX);
        let difference = totals.sub(&UsageMeasures {
            prompt_tokens: -1,
            cached_tokens: 1,
            ..Default::default()
        });
        assert_eq!(difference.prompt_tokens, i64::MAX);
        assert_eq!(difference.cached_tokens, i64::MIN);
    }

    #[test]
    fn session_info_carries_the_usage_ledger_and_tolerates_its_absence() {
        // 当前网关：用量账本随 /info 下发。
        let json = r#"{
            "model": "dfmodel-2026",
            "api_url": "http://x",
            "tools": [],
            "tool_refs": [],
            "total_tokens": 0,
            "context_window_tokens": 128000,
            "thinking": false,
            "yolo": false,
            "context_stats": {"message_count": 0, "total_tokens": 0},
            "usage": {
                "user_messages": 2,
                "human_messages": 1,
                "llm_calls": 3,
                "tool_calls": 1,
                "turns": 1,
                "prompt_tokens": 130,
                "completion_tokens": 25,
                "cached_tokens": 50,
                "llm_time_ms": 940,
                "tool_time_ms": 82
            }
        }"#;
        let info: SessionInfoResponse = serde_json::from_str(json).unwrap();
        let usage = info.usage.expect("usage present");
        assert_eq!(usage.user_messages, 2);
        assert_eq!(usage.human_messages, 1);
        assert_eq!(usage.llm_calls, 3);
        assert_eq!(usage.tool_calls, 1);
        assert_eq!(usage.turns, 1);
        assert_eq!(usage.prompt_tokens, 130);
        assert_eq!(usage.completion_tokens, 25);
        assert_eq!(usage.cached_tokens, 50);
        assert_eq!(usage.llm_time_ms, 940);
        assert_eq!(usage.tool_time_ms, 82);

        // 没有这个字段 → None，不报错；缺字段的账本按零补齐。
        let minimal = r#"{
            "model": "gpt-4o",
            "api_url": "http://x",
            "tools": [],
            "tool_refs": [],
            "total_tokens": 0,
            "context_window_tokens": 128000,
            "thinking": false,
            "yolo": false,
            "context_stats": {"message_count": 0, "total_tokens": 0}
        }"#;
        let info: SessionInfoResponse = serde_json::from_str(minimal).unwrap();
        assert!(info.usage.is_none());

        let partial: SessionUsage = serde_json::from_str(r#"{"prompt_tokens": 7}"#).unwrap();
        assert_eq!(partial.prompt_tokens, 7);
        assert_eq!(partial.turns, 0);
    }

    #[test]
    fn session_info_carries_model_identity_and_tolerates_absent_fields() {
        // Current gateway: reference word + provider fact + display label.
        let json = r#"{
            "model": "dfmodel-2026",
            "model_id": "ds-flash",
            "provider_name": "qoder",
            "model_display_name": "DeepSeek-Flash",
            "api_url": "http://x",
            "tools": [],
            "tool_refs": [],
            "total_tokens": 0,
            "context_window_tokens": 128000,
            "thinking": false,
            "yolo": false,
            "context_stats": {"message_count": 0, "total_tokens": 0}
        }"#;
        let info: SessionInfoResponse = serde_json::from_str(json).unwrap();
        assert_eq!(info.model, "dfmodel-2026");
        assert_eq!(info.model_id.as_deref(), Some("ds-flash"));
        assert_eq!(info.provider_name.as_deref(), Some("qoder"));
        assert_eq!(info.model_display_name.as_deref(), Some("DeepSeek-Flash"));

        // Optional model fields absent → None, no error.
        let minimal = r#"{
            "model": "gpt-4o",
            "api_url": "http://x",
            "tools": [],
            "tool_refs": [],
            "total_tokens": 0,
            "context_window_tokens": 128000,
            "thinking": false,
            "yolo": false,
            "context_stats": {"message_count": 0, "total_tokens": 0}
        }"#;
        let info: SessionInfoResponse = serde_json::from_str(minimal).unwrap();
        assert_eq!(info.model_id, None);
        assert_eq!(info.provider_name, None);
        assert_eq!(info.model_display_name, None);
    }

    #[test]
    fn session_list_entry_carries_the_model_quartet_and_tolerates_absent_fields() {
        // Current gateway: the list entry answers "which model does this session
        // run" without a per-session /info call.
        let json = r#"{
            "id": "20261009-210702-217d85f2",
            "name": "ps-model-display",
            "status": "inactive",
            "tags": [],
            "tag_meta": {},
            "model_id": "ds-flash",
            "model_name": "dfmodel-2026",
            "provider_name": "qoder",
            "model_display_name": "DeepSeek-Flash"
        }"#;
        let entry: SessionInfo = serde_json::from_str(json).unwrap();
        assert_eq!(entry.model_id.as_deref(), Some("ds-flash"));
        assert_eq!(entry.model_name.as_deref(), Some("dfmodel-2026"));
        assert_eq!(entry.provider_name.as_deref(), Some("qoder"));
        assert_eq!(entry.model_display_name.as_deref(), Some("DeepSeek-Flash"));

        // Optional model fields absent → None, no error.
        let minimal = r#"{
            "id": "20260101-000000-abcdef01",
            "name": "minimal-gateway",
            "status": "working",
            "tags": ["pin"],
            "tag_meta": {}
        }"#;
        let entry: SessionInfo = serde_json::from_str(minimal).unwrap();
        assert_eq!(entry.model_id, None);
        assert_eq!(entry.model_name, None);
        assert_eq!(entry.provider_name, None);
        assert_eq!(entry.model_display_name, None);

        // Reachable gateway degradation: the call name survives while the reference word is gone
        // (the recorded id was deleted from config); `model_name` alone is enough to say what the
        // session runs, so the display layer falls back on its own.
        let degraded = r#"{"id": "s1", "model_name": "ghost-upstream"}"#;
        let entry: SessionInfo = serde_json::from_str(degraded).unwrap();
        assert_eq!(entry.model_id, None);
        assert_eq!(entry.model_name.as_deref(), Some("ghost-upstream"));
        assert_eq!(entry.model_display_name, None);
    }

    #[test]
    fn session_list_decodes_the_gateways_naive_local_created_at() {
        // The gateway stamps `created_at` with `datetime.now()` — a local naive ISO string without
        // offset (the repo-wide wire convention, same as `last_interaction`). A non-null value must
        // not sink the whole list response or the watch snapshot / delta rows.
        let row = r#"{
            "id": "20261211-140745-1b2bb8db",
            "name": "naive-created-at",
            "created_at": "2026-12-11T14:07:45.123456",
            "last_interaction": "2026-12-11T14:07:45.123456",
            "status": "idle",
            "tags": [],
            "tag_meta": {}
        }"#;
        let info: SessionInfo = serde_json::from_str(row).unwrap();
        assert_eq!(
            serde_json::to_value(&info).unwrap()["created_at"],
            "2026-12-11T14:07:45.123456"
        );

        let list = format!(r#"{{"sessions":[{row}]}}"#);
        let resp: SessionListResponse = serde_json::from_str(&list).unwrap();
        assert_eq!(resp.sessions.len(), 1);

        let mut wire_row: serde_json::Value = serde_json::from_str(row).unwrap();
        wire_row["sort_time"] = serde_json::json!(1765433265.123456);
        let snapshot =
            serde_json::json!({"generation": 1, "seq": 0, "sessions": [wire_row.clone()]});
        let snap: SessionListSnapshot = serde_json::from_value(snapshot).unwrap();
        assert_eq!(snap.sessions.len(), 1);
        let delta = serde_json::json!({
            "generation": 1, "seq": 1, "upsert": [wire_row], "remove": []
        });
        let delta: SessionListDelta = serde_json::from_value(delta).unwrap();
        assert_eq!(delta.upsert.len(), 1);

        // Null / absent stay legal (sessions without a creation record).
        let null_row = r#"{"id": "s1", "created_at": null}"#;
        let info: SessionInfo = serde_json::from_str(null_row).unwrap();
        assert!(serde_json::to_value(&info).unwrap()["created_at"].is_null());
        let absent: SessionInfo = serde_json::from_str(r#"{"id": "s1"}"#).unwrap();
        assert!(serde_json::to_value(&absent).unwrap()["created_at"].is_null());
    }

    #[test]
    fn health_commit_optional() {
        // Dev builds inject no commit hash, so the field is absent → None.
        let minimal = r#"{
            "service": "wing-gateway",
            "status": "ok",
            "version": "dev",
            "uptime": 42
        }"#;
        let health: HealthResponse = serde_json::from_str(minimal).unwrap();
        assert_eq!(health.commit, None);

        // Current gateway reports the build commit.
        let current = r#"{
            "service": "wing-gateway",
            "status": "ok",
            "version": "0.4.1",
            "commit": "3e6e472",
            "uptime": 42
        }"#;
        let health: HealthResponse = serde_json::from_str(current).unwrap();
        assert_eq!(health.commit.as_deref(), Some("3e6e472"));
    }

    #[test]
    fn session_info_requires_tool_refs_and_serializes_empty_selection() {
        let missing = r#"{
            "model": "gpt-4o",
            "api_url": "http://x",
            "tools": [],
            "total_tokens": 0,
            "context_window_tokens": 128000,
            "thinking": false,
            "yolo": false,
            "context_stats": {"message_count": 0, "total_tokens": 0}
        }"#;
        let error = serde_json::from_str::<SessionInfoResponse>(missing).unwrap_err();
        assert!(error.to_string().contains("tool_refs"), "{error}");
        let valid = r#"{
            "model": "gpt-4o",
            "api_url": "http://x",
            "tools": [],
            "tool_refs": [],
            "total_tokens": 0,
            "context_window_tokens": 128000,
            "thinking": false,
            "yolo": false,
            "context_stats": {"message_count": 0, "total_tokens": 0}
        }"#;
        let info: SessionInfoResponse = serde_json::from_str(valid).unwrap();
        let encoded = serde_json::to_value(&info).unwrap();
        assert_eq!(encoded["tool_refs"], serde_json::json!([]));
    }

    /// 请求体只发 `model_id`：`model` / `provider` 必须不存在（两者已删）。
    #[test]
    fn update_and_override_requests_carry_only_model_id() {
        let update = UpdateSessionRequest {
            session_id: "s1".into(),
            model_id: Some("ds-flash".into()),
            ..Default::default()
        };
        assert_eq!(
            serde_json::to_value(&update).unwrap(),
            serde_json::json!({"session_id": "s1", "model_id": "ds-flash"})
        );

        let override_ = AgentOverride {
            model_id: Some("ds-flash".into()),
            yolo: Some(true),
            ..Default::default()
        };
        assert_eq!(
            serde_json::to_value(&override_).unwrap(),
            serde_json::json!({"model_id": "ds-flash", "yolo": true})
        );

        // 全空体里没有任何模型字段残留。
        let empty = serde_json::to_value(UpdateSessionRequest {
            session_id: "s1".into(),
            ..Default::default()
        })
        .unwrap();
        assert!(empty.get("model").is_none() && empty.get("provider").is_none());

        // `tools`（全量替换）：显式给出的数组原样上线，None 时不出现该键
        // ——端点按「键缺席 = 不动工具集」处理部分更新。
        let tools = UpdateSessionRequest {
            session_id: "s1".into(),
            tools: Some(vec!["core.Bash".into(), "Read".into()]),
            ..Default::default()
        };
        assert_eq!(
            serde_json::to_value(&tools).unwrap(),
            serde_json::json!({"session_id": "s1", "tools": ["core.Bash", "Read"]})
        );
        assert!(empty.get("tools").is_none());
        assert!(empty.get("tools_add").is_none() && empty.get("tools_remove").is_none());
        let incremental = UpdateSessionRequest {
            session_id: "s1".into(),
            tools_add: Some(vec!["Read".into()]),
            tools_remove: Some(vec!["core.Bash".into()]),
            ..Default::default()
        };
        assert_eq!(
            serde_json::to_value(&incremental).unwrap(),
            serde_json::json!({
                "session_id": "s1",
                "tools_add": ["Read"],
                "tools_remove": ["core.Bash"]
            })
        );
    }

    // ── /api/models 目录（对象数组 + id 引用词） ──────

    /// 现行网关的形状：对象数组，`id` / `name` / `display_name` / `description` /
    /// `context_window_tokens` / `keep_recent_tokens` / `capabilities`；
    /// `display_name: null` / 缺 `description` / 缺窗口 / 缺 `capabilities` 全部容忍。
    #[test]
    fn models_response_decodes_the_object_array_with_ids() {
        let json = r#"{
            "providers": [{
                "provider": "qoder",
                "models": [
                    {"id": "dfmodel", "name": "dfmodel", "display_name": null,
                     "description": null, "capabilities": null},
                    {"id": "ds-flash", "name": "dfmodel-2026", "display_name": "DeepSeek-Flash",
                     "context_window_tokens": 128000, "keep_recent_tokens": 16000},
                    {"id": "bare", "name": "bare"}
                ]
            }]
        }"#;
        let resp: ModelsResponse = serde_json::from_str(json).unwrap();
        let group = &resp.providers[0];
        assert_eq!(group.models.len(), 3);

        // null display_name / capabilities → 回落调用名 / vision=false；窗口未声明 → None。
        let first = &group.models[0];
        assert_eq!(first.id, "dfmodel");
        assert_eq!(first.name, "dfmodel");
        assert_eq!(first.display_name, None);
        assert_eq!(first.description, None);
        assert_eq!(first.context_window_tokens, None);
        assert_eq!(first.keep_recent_tokens, None);
        assert!(!first.capabilities.vision);
        assert_eq!(first.display_label(), "dfmodel");

        // id ≠ name：展示名 / 描述如实解析。
        let second = group.find("ds-flash").expect("id lookup");
        assert_eq!(second.name, "dfmodel-2026");
        assert_eq!(second.display_name.as_deref(), Some("DeepSeek-Flash"));
        assert_eq!(second.display_label(), "DeepSeek-Flash");
        assert_eq!(group.label_for("ds-flash"), "DeepSeek-Flash");

        // 窗口字段如实解析（生效值由网关给出，客户端不猜默认）。
        assert_eq!(second.context_window_tokens, Some(128_000));
        assert_eq!(second.keep_recent_tokens, Some(16_000));
        let third = group.find("bare").expect("id lookup");
        assert_eq!(third.context_window_tokens, None);
        assert_eq!(third.keep_recent_tokens, None);

        // 未命中：`find` = None，`label_for` 回落 id 本身。
        assert!(group.find("nope").is_none());
        assert_eq!(group.label_for("nope"), "nope");
    }

    /// 空串 / 纯空白 `display_name` 与缺省等价；capabilities.vision 如实解析。
    #[test]
    fn display_label_falls_back_on_blank_names_and_reads_capabilities() {
        let json = r#"{
            "providers": [{
                "provider": "p",
                "models": [
                    {"id": "a", "name": "a", "display_name": "",
                     "capabilities": {"vision": true}},
                    {"id": "b", "name": "b", "display_name": "   "},
                    {"id": "c", "name": "c", "display_name": " DeepSeek-Flash "}
                ]
            }]
        }"#;
        let resp: ModelsResponse = serde_json::from_str(json).unwrap();
        let group = &resp.providers[0];
        assert_eq!(group.label_for("a"), "a", "空串展示名回落调用名");
        assert_eq!(group.label_for("b"), "b", "纯空白展示名回落调用名");
        assert!(group.find("a").unwrap().capabilities.vision);
        assert!(!group.find("b").unwrap().capabilities.vision);
        // 带内容但两端有空白仍然有效（只做判定，不改写声明的值）。
        assert_eq!(group.label_for("c"), " DeepSeek-Flash ");

        // provider 级响应也容忍缺省（最小响应）。
        let empty: ModelsResponse = serde_json::from_str(r#"{"providers": []}"#).unwrap();
        assert!(empty.providers.is_empty());
        let no_providers: ModelsResponse = serde_json::from_str("{}").unwrap();
        assert!(no_providers.providers.is_empty());
    }

    /// `models: null` 与缺省等价（空表）——整条响应仍可解析。
    #[test]
    fn models_null_decodes_as_empty() {
        let json = r#"{"providers": [{"provider": "qoder", "models": null}]}"#;
        let resp: ModelsResponse = serde_json::from_str(json).unwrap();
        assert!(resp.providers[0].models.is_empty());
        assert_eq!(resp.providers[0].label_for("dfmodel"), "dfmodel");
    }
}

#[cfg(test)]
mod settings_tests {
    use super::*;
    use serde_json::Value;
    use serde_json::json;

    /// 全字段节点：**每个**字段都显式给出。
    ///
    /// 用它做「输入 ↔ 结构」的逐值 round-trip——键全在场时，解码 → 编码必须与输入
    /// **逐值相等**，这是"没有漏字段 / 没有改名 / 没有默认值污染"的机器证据。
    const FULL_SCALAR_NODE: &str = r#"{
        "key": "port",
        "path": "gateway.port",
        "title": "监听端口",
        "doc": "网关监听的 TCP 端口。",
        "notes": ["改它需要重启网关。", "0 会被操作系统当成随机端口。"],
        "example": "32523",
        "order": 7,
        "kind": "int",
        "required": true,
        "nullable": true,
        "default": 32523,
        "has_default": true,
        "min": 1.0,
        "max": 65535.0,
        "exclusive_min": true,
        "exclusive_max": false,
        "min_length": 1,
        "pattern": "^[0-9]+$",
        "choices": [{"value": "fast", "doc": "快速"}, {"value": "slow", "doc": null}],
        "min_items": 1,
        "max_items": 8,
        "secret": false,
        "apply": "restart",
        "editable": false,
        "section": "Gateway",
        "section_doc": "网关进程的绑定与超时。",
        "children": [],
        "element": null,
        "variants": null,
        "summary_fields": ["name", "protocol"],
        "value_hint": "color"
    }"#;

    /// 完整目录树样本：递归（providers → models → capabilities）、三种列表
    /// （标量列表 / 对象列表 / union 列表）、四个生效域、密文、map、分组、readonly。
    const SCHEMA_FIXTURE: &str = r#"{
        "version": "0.4.1",
        "config_path": "/home/u/.wing/core/config.yaml",
        "groups": [
            {"id": "providers", "title": "Providers", "doc": "至少声明一个 provider。",
             "members": ["providers"]},
            {"id": "advanced", "title": "Advanced", "doc": "网关与日志。",
             "members": ["gateway", "log"]}
        ],
        "root": {
            "key": "config", "path": "config", "title": "Wing 配置", "doc": "网关的全部配置。",
            "kind": "object",
            "children": [
                {
                    "key": "providers", "path": "providers", "title": "Providers",
                    "doc": "模型 provider 声明。", "kind": "list", "min_items": 1,
                    "has_default": true, "order": 0,
                    "section": "Providers", "section_doc": "至少声明一个 provider。",
                    "element": {
                        "key": "[]", "path": "providers[]", "title": "Provider",
                        "doc": "一个 provider。", "kind": "object",
                        "summary_fields": ["name", "protocol", "base_url"],
                        "children": [
                            {"key": "name", "path": "providers[].name", "title": "名称",
                             "doc": "Provider 标识（全局唯一）。", "kind": "str", "required": true,
                             "pattern": "^[a-zA-Z0-9_-]+$", "example": "default",
                             "apply": "next_session", "order": 0},
                            {"key": "protocol", "path": "providers[].protocol", "title": "协议",
                             "doc": "协议类型。", "kind": "enum", "has_default": true,
                             "default": "openai", "order": 1,
                             "choices": [
                                 {"value": "openai", "doc": "OpenAI 兼容协议"},
                                 {"value": "anthropic", "doc": "Anthropic Messages 协议"}]},
                            {"key": "api_key", "path": "providers[].api_key", "title": "API 密钥",
                             "doc": "API 密钥。", "kind": "secret", "secret": true, "order": 2},
                            {"key": "timeout_first_chunk", "path": "providers[].timeout_first_chunk",
                             "title": "流式首块超时（秒）", "doc": "这是响应头超时。",
                             "notes": ["响应体停滞另有硬编码 120s 判定。"], "kind": "float",
                             "has_default": true, "default": 300.0, "min": 0.0,
                             "exclusive_min": true, "order": 3},
                            {"key": "extra_body", "path": "providers[].extra_body",
                             "title": "额外字段", "doc": "透传到 request body 顶层。",
                             "kind": "map", "has_default": true, "order": 4},
                            {
                                "key": "models", "path": "providers[].models", "title": "模型声明",
                                "doc": "模型声明（目录的唯一来源）。", "kind": "list",
                                "min_items": 1, "order": 5,
                                "element": {
                                    "key": "[]", "path": "providers[].models[]",
                                    "title": "模型声明", "doc": "模型声明对象。", "kind": "object",
                                    "children": [
                                        {"key": "id", "path": "providers[].models[].id",
                                         "title": "引用词", "doc": "全局唯一引用词。",
                                         "kind": "str", "required": true},
                                        {"key": "display_name",
                                         "path": "providers[].models[].display_name",
                                         "title": "展示名", "doc": "人类可读展示名。",
                                         "kind": "str", "nullable": true},
                                        {"key": "capabilities",
                                         "path": "providers[].models[].capabilities",
                                         "title": "能力", "doc": "声明能力。", "kind": "object",
                                         "children": [
                                             {"key": "vision",
                                              "path": "providers[].models[].capabilities.vision",
                                              "title": "视觉", "doc": "是否支持图片输入。",
                                              "kind": "bool", "has_default": true,
                                              "default": false}]}
                                    ]}
                            }
                        ]
                    }
                },
                {
                    "key": "gateway", "path": "gateway", "title": "Gateway",
                    "doc": "网关进程。", "kind": "object", "section": "Gateway", "order": 1,
                    "children": [
                        {"key": "host", "path": "gateway.host", "title": "监听地址",
                         "doc": "监听地址。", "kind": "str", "has_default": true,
                         "default": "127.0.0.1", "apply": "restart", "order": 0},
                        {"key": "port", "path": "gateway.port", "title": "端口",
                         "doc": "监听端口。", "kind": "int", "has_default": true,
                         "default": 32523, "min": 1.0, "max": 65535.0, "apply": "restart",
                         "order": 1},
                        {"key": "auth", "path": "gateway.auth", "title": "鉴权",
                         "doc": "API key 鉴权。", "kind": "object", "order": 2,
                         "children": [
                             {"key": "enabled", "path": "gateway.auth.enabled", "title": "启用",
                              "doc": "是否启用。", "kind": "bool", "has_default": true,
                              "default": false},
                             {"key": "keys", "path": "gateway.auth.keys", "title": "密钥",
                              "doc": "允许的 key。", "kind": "list",
                              "element": {"key": "[]", "path": "gateway.auth.keys[]",
                                          "title": "密钥项", "doc": "一个 key。", "kind": "object",
                                          "children": [
                                              {"key": "name", "path": "gateway.auth.keys[].name",
                                               "title": "名字", "doc": "标识。", "kind": "str"},
                                              {"key": "key", "path": "gateway.auth.keys[].key",
                                               "title": "key", "doc": "密钥。", "kind": "secret",
                                               "secret": true}]}}
                         ]}
                    ]
                },
                {
                    "key": "log", "path": "log", "title": "Logging", "doc": "日志。",
                    "kind": "object", "section": "Logging", "order": 2,
                    "children": [
                        {"key": "level", "path": "log.level", "title": "级别", "doc": "日志级别。",
                         "kind": "enum", "has_default": true, "default": "INFO", "apply": "hot",
                         "choices": [{"value": "DEBUG", "doc": null}, {"value": "INFO", "doc": null},
                                     {"value": "WARNING", "doc": null},
                                     {"value": "ERROR", "doc": null}]},
                        {"key": "file", "path": "log.file", "title": "日志文件",
                         "doc": "由启动参数决定。", "kind": "str", "apply": "readonly",
                         "editable": false}
                    ]
                }
            ]
        }
    }"#;

    fn schema() -> SettingsSchemaResponse {
        serde_json::from_str(SCHEMA_FIXTURE).expect("schema fixture 必须是合法响应")
    }

    // ── 模型形状 ──────────────────────────────────────────────

    #[test]
    fn full_scalar_node_round_trips_field_by_field() {
        let input: Value = serde_json::from_str(FULL_SCALAR_NODE).unwrap();
        let node: SettingNode = serde_json::from_str(FULL_SCALAR_NODE).unwrap();

        // 身份
        assert_eq!(node.key, "port");
        assert_eq!(node.path, "gateway.port");
        assert_eq!(node.title, "监听端口");
        assert_eq!(node.doc, "网关监听的 TCP 端口。");
        assert_eq!(
            node.notes,
            vec![
                "改它需要重启网关。".to_string(),
                "0 会被操作系统当成随机端口。".to_string()
            ]
        );
        assert_eq!(node.example.as_deref(), Some("32523"));
        assert_eq!(node.order, 7);
        // 类型与约束
        assert_eq!(node.kind, SettingKind::Int);
        assert!(node.required);
        assert!(node.nullable);
        assert_eq!(node.default, Some(json!(32523)));
        assert!(node.has_default);
        assert_eq!(node.min, Some(1.0));
        assert_eq!(node.max, Some(65535.0));
        assert!(node.exclusive_min);
        assert!(!node.exclusive_max);
        assert_eq!(node.min_length, Some(1));
        assert_eq!(node.pattern.as_deref(), Some("^[0-9]+$"));
        assert_eq!(node.choices.len(), 2);
        assert_eq!(node.choices[0].value, "fast");
        assert_eq!(node.choices[0].doc.as_deref(), Some("快速"));
        assert_eq!(node.choices[1].value, "slow");
        assert_eq!(node.choices[1].doc, None);
        assert_eq!(node.min_items, Some(1));
        assert_eq!(node.max_items, Some(8));
        // 语义 / 分组
        assert!(!node.secret);
        assert_eq!(node.apply, ApplyScope::Restart);
        assert!(!node.editable);
        assert_eq!(node.section.as_deref(), Some("Gateway"));
        assert_eq!(node.section_doc.as_deref(), Some("网关进程的绑定与超时。"));
        // 结构 / 渲染
        assert!(node.children.is_empty());
        assert!(node.element.is_none());
        assert!(node.variants.is_none());
        assert_eq!(
            node.summary_fields,
            vec!["name".to_string(), "protocol".to_string()]
        );
        assert_eq!(node.value_hint.as_deref(), Some("color"));

        // 键全在场时：解码 → 编码与输入逐值相等（漏字段 / 改名 / 默认值污染都过不了这关）
        assert_eq!(serde_json::to_value(&node).unwrap(), input);
        // 文本往返（结构视图）仍然相等
        let again: SettingNode =
            serde_json::from_str(&serde_json::to_string(&node).unwrap()).unwrap();
        assert_eq!(again, node);
    }

    #[test]
    fn absent_optional_keys_fall_back_to_the_declared_defaults() {
        // 只有必填键（key / path / title / doc / kind）——最小实现的形状。
        let json = r#"{"key": "yolo", "path": "yolo", "title": "Yolo",
                       "doc": "免确认执行。", "kind": "bool"}"#;
        let node: SettingNode = serde_json::from_str(json).unwrap();

        assert!(node.notes.is_empty());
        assert!(node.example.is_none());
        assert_eq!(node.order, 0);
        assert!(!node.required && !node.nullable && !node.has_default);
        assert!(node.default.is_none() && node.min.is_none() && node.max.is_none());
        assert!(!node.exclusive_min && !node.exclusive_max);
        assert!(node.min_length.is_none() && node.min_items.is_none() && node.max_items.is_none());
        assert!(node.choices.is_empty() && node.pattern.is_none());
        assert!(!node.secret);
        assert_eq!(node.apply, ApplyScope::Hot, "apply 缺省 = hot");
        assert!(node.editable, "editable 缺省 = true");
        assert!(node.section.is_none() && node.section_doc.is_none());
        assert!(node.children.is_empty() && node.element.is_none() && node.variants.is_none());
        assert!(node.summary_fields.is_empty() && node.value_hint.is_none());
    }

    #[test]
    fn schema_response_decodes_the_recursive_catalog() {
        let resp = schema();
        assert_eq!(resp.version, "0.4.1");
        assert_eq!(resp.config_path, "/home/u/.wing/core/config.yaml");

        let root = &resp.root;
        assert_eq!(root.kind, SettingKind::Object);
        assert_eq!(root.key, "config");
        assert_eq!(
            root.path, "config",
            "P2：真实网关的根节点 key == path == \"config\""
        );
        assert_eq!(root.display_label(), "Wing 配置");
        assert!(root.is_structural());

        let providers = root.node_at("providers").unwrap();
        assert_eq!(providers.kind, SettingKind::List);
        assert_eq!(providers.min_items, Some(1));
        assert!(providers.has_default, "list 也可以有默认值（默认工厂）");
        assert_eq!(providers.section.as_deref(), Some("Providers"));
        assert_eq!(
            providers.section_doc.as_deref(),
            Some("至少声明一个 provider。")
        );
        assert!(providers.variants.is_none(), "单一元素类型的列表走 element");

        let element = providers.element.as_deref().unwrap();
        assert_eq!(element.key, "[]");
        assert_eq!(element.path, "providers[]");
        assert_eq!(
            element.summary_fields,
            vec![
                "name".to_string(),
                "protocol".to_string(),
                "base_url".to_string()
            ]
        );

        // 深层标量：path 里 [] 与 [i] 混用；kind / 默认值 / 约束如实解码
        let models = root.node_at("providers[0].models").unwrap();
        assert_eq!(models.path, "providers[].models");
        let model_element = models.element.as_deref().unwrap();
        assert_eq!(model_element.kind, SettingKind::Object);
        assert_eq!(model_element.path, "providers[].models[]");
        assert!(models.variants.is_none());

        let vision = model_element.node_at("capabilities.vision").unwrap();
        assert_eq!(vision.path, "providers[].models[].capabilities.vision");
        assert_eq!(vision.kind, SettingKind::Bool);
        assert_eq!(vision.default, Some(json!(false)));

        // map 与密文
        assert_eq!(
            root.node_at("providers[0].extra_body").unwrap().kind,
            SettingKind::Map
        );
        assert!(root.node_at("providers[0].api_key").unwrap().secret);
        assert_eq!(
            root.node_at("gateway.auth.keys[0].key").unwrap().kind,
            SettingKind::Secret
        );

        // 四个生效域都到位
        assert_eq!(
            root.node_at("providers[0].name").unwrap().apply,
            ApplyScope::NextSession
        );
        assert_eq!(
            root.node_at("gateway.port").unwrap().apply,
            ApplyScope::Restart
        );
        assert_eq!(root.node_at("log.level").unwrap().apply, ApplyScope::Hot);
        let log_file = root.node_at("log.file").unwrap();
        assert_eq!(log_file.apply, ApplyScope::Readonly);
        assert!(!log_file.editable);

        // 分组表（面板左列锚点的唯一来源）：顺序 / id / 成员都在 wire 上。
        assert_eq!(resp.groups.len(), 2);
        assert_eq!(resp.groups[0].id, "providers");
        assert_eq!(resp.groups[0].title, "Providers");
        assert_eq!(resp.groups[0].doc, "至少声明一个 provider。");
        assert_eq!(resp.groups[0].members, vec!["providers".to_string()]);
        assert_eq!(
            resp.groups[1].members,
            vec!["gateway".to_string(), "log".to_string()]
        );

        // 整棵树的不动点：编码 → 解码 → 编码必须逐值相同（字段名双向一致、无字段丢失）
        let v1 = serde_json::to_value(&resp).unwrap();
        let again: SettingsSchemaResponse = serde_json::from_value(v1.clone()).unwrap();
        assert_eq!(serde_json::to_value(&again).unwrap(), v1);
    }

    #[test]
    fn a_schema_without_groups_fails_to_decode() {
        // `groups` 是必填：后端恒声明，缺键就是协议错误。
        let json = r#"{
            "version": "0.4.0",
            "config_path": "/home/u/.wing/core/config.yaml",
            "root": {"key": "config", "path": "config", "title": "配置", "doc": "",
                     "kind": "object"}
        }"#;
        assert!(serde_json::from_str::<SettingsSchemaResponse>(json).is_err());

        // 显式空表是合法的：没有分组（面板只画兜底锚点）。
        let empty = json.replace(r#""config_path""#, r#""groups": [], "config_path""#);
        assert!(
            serde_json::from_str::<SettingsSchemaResponse>(&empty)
                .expect("explicit empty table decodes")
                .groups
                .is_empty()
        );
    }

    // ── 前向兼容 ──────────────────────────────────────────────

    #[test]
    fn unknown_enum_values_and_extra_fields_do_not_break_decoding() {
        // "来自更新版网关"的节点：不认识的 kind / apply / 字段，但已知字段必须照常解出来。
        let json = r#"{
            "key": "shiny", "path": "shiny", "title": "T", "doc": "D",
            "kind": "quantum", "apply": "eventually", "editable": true,
            "notes": ["旧版本读不了这个 kind，但要照常显示说明。"],
            "min": 1.5, "section": "Future",
            "future_field": {"nested": [1, 2, 3]},
            "children": [
                {"key": "n", "path": "shiny.n", "title": "N", "doc": "D", "kind": "int"},
                {"key": "hatch", "path": "shiny.hatch", "title": "H", "doc": "D",
                 "kind": "hologram"}
            ]
        }"#;
        let node: SettingNode = serde_json::from_str(json).unwrap();
        assert_eq!(node.kind, SettingKind::Unknown("quantum".into()));
        assert_eq!(node.kind.as_str(), "quantum");
        assert_eq!(node.apply, ApplyScope::Unknown("eventually".into()));
        assert_eq!(node.apply.as_str(), "eventually");
        // 同一个 payload 里的已知字段不受影响
        assert_eq!(node.notes.len(), 1);
        assert_eq!(node.min, Some(1.5));
        assert_eq!(node.section.as_deref(), Some("Future"));
        assert!(node.editable);
        assert_eq!(node.children.len(), 2);
        assert_eq!(node.children[0].kind, SettingKind::Int);
        assert_eq!(
            node.children[1].kind,
            SettingKind::Unknown("hologram".into())
        );
        // 未知值原样回写（拼写不丢：诊断与 round-trip 都需要它）
        let encoded = serde_json::to_value(&node).unwrap();
        assert_eq!(encoded["kind"], json!("quantum"));
        assert_eq!(encoded["apply"], json!("eventually"));
        assert_eq!(encoded["children"][1]["kind"], json!("hologram"));

        // 密文状态同样容错
        let state: SecretState =
            serde_json::from_str(r#"{"state": "rotated", "hint": "ab12"}"#).unwrap();
        assert_eq!(state.state, SecretPresence::Unknown("rotated".into()));
        assert_eq!(state.state.as_str(), "rotated");
        assert_eq!(state.hint.as_deref(), Some("ab12"));

        // 已知拼写仍走已知变体（容错不能吞掉正常值）
        assert_eq!(SettingKind::from_wire("secret"), SettingKind::Secret);
        assert_eq!(SettingKind::from_wire("enum"), SettingKind::Enum);
        assert_eq!(ApplyScope::from_wire("hot"), ApplyScope::Hot);
        assert_eq!(
            ApplyScope::from_wire("next_tui_start"),
            ApplyScope::NextTuiStart
        );
        assert_eq!(ApplyScope::NextTuiStart.as_str(), "next_tui_start");
        assert_eq!(ApplyScope::from_wire("readonly"), ApplyScope::Readonly);
        assert_eq!(SecretPresence::from_wire("absent"), SecretPresence::Absent);
        assert_eq!(SecretPresence::from_wire("empty"), SecretPresence::Empty);
        assert_eq!(SecretPresence::from_wire("set"), SecretPresence::Set);
    }

    #[test]
    fn responses_tolerate_extra_fields_and_unknown_problem_kinds() {
        // 响应里出现了这个构建不认识的字段 / 问题种类：已知字段照常读到。
        let resp: SettingsGetResponse = serde_json::from_str(
            r#"{
                "values": {"gateway": {"port": 1}},
                "initial_template": false,
                "fingerprint": "sha256:0",
                "config_path": "/tmp/c.yaml",
                "future_top_level": true,
                "problems": [{"path": "gateway.port", "kind": "brand_new_kind",
                              "message": "m", "hint": null, "code": 7}]
            }"#,
        )
        .unwrap();
        assert_eq!(resp.fingerprint, "sha256:0");
        assert_eq!(resp.values["gateway"]["port"], json!(1));
        assert_eq!(resp.problems[0].kind, "brand_new_kind");
        assert_eq!(resp.problems[0].hint, None);

        let status: SettingsStatusResponse = serde_json::from_str(
            r#"{"valid": true, "setup_mode": false, "problems": [], "fingerprint": "sha256:1",
                "extra": [1]}"#,
        )
        .unwrap();
        assert!(status.valid);
        assert_eq!(status.fingerprint.as_deref(), Some("sha256:1"));

        let set: SettingsSetResponse = serde_json::from_str(
            r#"{"ok": true, "fingerprint": "sha256:2", "warnings": [], "future": "ok"}"#,
        )
        .unwrap();
        assert!(set.ok);
        assert_eq!(set.fingerprint, "sha256:2");
    }

    // ── 路径文法与寻址 ────────────────────────────────────────

    #[test]
    fn parse_path_enforces_the_frozen_grammar() {
        assert_eq!(
            parse_path("gateway.port").unwrap(),
            vec![
                PathStep::Key("gateway".into()),
                PathStep::Key("port".into())
            ]
        );
        assert_eq!(
            parse_path("providers[0].models[]").unwrap(),
            vec![
                PathStep::Key("providers".into()),
                PathStep::Index(0),
                PathStep::Key("models".into()),
                PathStep::Element,
            ]
        );
        assert_eq!(
            parse_path("_a1").unwrap(),
            vec![PathStep::Key("_a1".into())]
        );
        assert_eq!(
            parse_path(r#"a["dev\".one]"].port"#).unwrap(),
            vec![
                PathStep::Key("a".into()),
                PathStep::MapKey("dev\".one]".into()),
                PathStep::Key("port".into()),
            ]
        );
        assert_eq!(parse_path("").unwrap(), Vec::new());
        for bad in [
            "a.",
            ".a",
            "a..b",
            "a[",
            "a]",
            "a[x]",
            r#"a["dev.one]"#,
            r#"a["dev.one"]suffix"#,
            r#"a["\q"]"#,
            "a[0",
            "a[0]x",
            "a[]]",
            "a[+1]",
            "a[-1]",
            "1a",
            "a-b",
            "a[999999999999999999999999]",
        ] {
            assert!(parse_path(bad).is_none(), "{bad} 必须判非法");
        }
    }

    #[test]
    fn node_at_resolves_fleet_host_map_paths() {
        let mut root = schema().root;
        root.children.push(serde_json::from_value(json!({
            "key": "fleet", "path": "fleet", "title": "Fleet", "doc": "", "kind": "object",
            "children": [{
                "key": "hosts", "path": "fleet.hosts", "title": "Hosts", "doc": "", "kind": "map",
                "element": {
                    "key": "[]", "path": "fleet.hosts[]", "title": "Host", "doc": "", "kind": "object",
                    "children": [
                        {"key": "hostname", "path": "fleet.hosts[].hostname", "title": "Hostname", "doc": "", "kind": "str"},
                        {"key": "user", "path": "fleet.hosts[].user", "title": "User", "doc": "", "kind": "str"},
                        {"key": "port", "path": "fleet.hosts[].port", "title": "Port", "doc": "", "kind": "int"},
                        {"key": "api_key", "path": "fleet.hosts[].api_key", "title": "API key", "doc": "", "kind": "secret", "secret": true},
                    ]
                }
            }]
        })).unwrap());

        for (path, template, kind) in [
            (
                "fleet.hosts.dev.port",
                "fleet.hosts[].port",
                SettingKind::Int,
            ),
            (
                r#"fleet.hosts["dev.one"].port"#,
                "fleet.hosts[].port",
                SettingKind::Int,
            ),
            (
                r#"fleet.hosts["dev.one"].api_key"#,
                "fleet.hosts[].api_key",
                SettingKind::Secret,
            ),
            ("fleet.hosts.dev", "fleet.hosts[]", SettingKind::Object),
            ("fleet.hosts", "fleet.hosts", SettingKind::Map),
            ("fleet.hosts[].port", "fleet.hosts[].port", SettingKind::Int),
        ] {
            let node = root
                .node_at(path)
                .unwrap_or_else(|| panic!("missing node for {path}"));
            assert_eq!(node.path, template);
            assert_eq!(node.secret, kind == SettingKind::Secret);
            assert_eq!(node.kind, kind);
        }
        let unknown = r#"fleet.hosts["dev.one"].nope"#;
        assert!(parse_path(unknown).is_some());
        assert!(root.node_at(unknown).is_none());
        assert!(root.node_at("fleet.hosts[0].port").is_none());
        assert!(root.node_at(r#"gateway["port"]"#).is_none());
    }

    #[test]
    fn node_at_follows_the_frozen_path_grammar() {
        let root = schema().root;

        // 具体下标 / 模板下标 / 多级 / 嵌套对象
        assert_eq!(root.node_at("gateway.port").unwrap().kind, SettingKind::Int);
        assert_eq!(
            root.node_at("gateway.auth.keys[1].key").unwrap().path,
            "gateway.auth.keys[].key"
        );
        assert_eq!(
            root.node_at("providers[3].name").unwrap().path,
            "providers[].name"
        );
        assert_eq!(
            root.node_at("gateway.auth.keys[].name").unwrap().path,
            "gateway.auth.keys[].name"
        );
        // 根名是可选的路径前缀（P2：根节点的 key == path == "config"，两种写法都得能寻址）
        assert_eq!(
            root.node_at("config.gateway.port").unwrap().path,
            "gateway.port"
        );
        assert_eq!(
            root.node_at("gateway.port").unwrap().path,
            "gateway.port",
            "无前缀同样能寻址"
        );
        assert_eq!(root.node_at("config").unwrap().key, "config");
        // 空路径 = 根自己
        assert_eq!(root.node_at("").unwrap().key, "config");

        // 不存在的段 / 下标挂在非列表上
        assert!(root.node_at("gateway.nope").is_none());
        assert!(root.node_at("nope").is_none());
        assert!(root.node_at("gateway[0]").is_none());
        assert!(root.node_at("providers[0].nope").is_none());

        // 单一元素形态的列表：下标直接落到元素模板
        assert_eq!(
            root.node_at("providers[0].models[0]").unwrap().path,
            "providers[].models[]"
        );
        assert_eq!(
            root.node_at("providers[0].models[0].id").unwrap().path,
            "providers[].models[].id"
        );
        assert_eq!(
            root.node_at("providers[].models[]").unwrap().path,
            "providers[].models[]"
        );

        // 下标不查界：catalog 是模板，不知道文档有多长
        assert_eq!(
            root.node_at("providers[9].api_key").unwrap().path,
            "providers[].api_key"
        );
    }

    #[test]
    fn display_label_and_is_structural_are_declaration_level_views() {
        let root = schema().root;
        assert_eq!(root.display_label(), "Wing 配置");
        assert_eq!(
            root.node_at("providers").unwrap().display_label(),
            "Providers"
        );
        assert!(root.is_structural());
        assert!(root.node_at("providers").unwrap().is_structural());
        assert!(!root.node_at("gateway.port").unwrap().is_structural());

        // 空 title / 纯空白 title 回落 key；未知 kind 不是结构节点
        let mut odd: SettingNode = serde_json::from_str(
            r#"{"key": "k", "path": "k", "title": "", "doc": "d", "kind": "quantum"}"#,
        )
        .unwrap();
        assert_eq!(odd.display_label(), "k");
        assert!(!odd.is_structural());
        odd.title = "   ".into();
        assert_eq!(odd.display_label(), "k");
        odd.title = "真标签".into();
        assert_eq!(odd.display_label(), "真标签");
    }

    #[test]
    fn leaves_are_depth_first_and_descend_into_elements_and_variants() {
        let node: SettingNode = serde_json::from_str(
            r#"{
                "key": "root", "path": "", "title": "R", "doc": "D", "kind": "object",
                "children": [
                    {"key": "a", "path": "a", "title": "A", "doc": "D", "kind": "str"},
                    {"key": "items", "path": "items", "title": "I", "doc": "D", "kind": "list",
                     "element": {"key": "[]", "path": "items[]", "title": "E", "doc": "D",
                                 "kind": "object",
                                 "children": [{"key": "flag", "path": "items[].flag",
                                               "title": "F", "doc": "D", "kind": "bool"}]}},
                    {"key": "mixed", "path": "mixed", "title": "M", "doc": "D", "kind": "list",
                     "variants": [
                         {"key": "[]", "path": "mixed[]", "title": "S", "doc": "D", "kind": "str"},
                         {"key": "[]", "path": "mixed[]", "title": "O", "doc": "D",
                          "kind": "object",
                          "children": [{"key": "n", "path": "mixed[].n", "title": "N",
                                        "doc": "D", "kind": "int"}]}]},
                    {"key": "empty_obj", "path": "empty_obj", "title": "EO", "doc": "D",
                     "kind": "object"},
                    {"key": "degenerate_list", "path": "degenerate_list", "title": "DL",
                     "doc": "D", "kind": "list"}
                ]
            }"#,
        )
        .unwrap();

        let paths: Vec<&str> = node.leaves().map(|leaf| leaf.path.as_str()).collect();
        assert_eq!(
            paths,
            [
                "a",
                "items[].flag",
                "mixed[]",
                "mixed[].n",
                "empty_obj",
                "degenerate_list",
            ]
        );
        assert_eq!(node.leaves().count(), 6);

        // 目录 fixture 的叶子数：providers 下的标量（name/protocol/api_key/
        // timeout_first_chunk/extra_body）+ models 对象的叶子（id/display_name/
        // capabilities.vision）+ gateway 下的（host/port/enabled/keys 两项）+ log 下的两项。
        assert_eq!(schema().root.leaves().count(), 15);
    }

    // ── 响应 / 请求形状 ───────────────────────────────────────

    /// `warnings` 是必填：空表 = 没有说明（一切正常），有值 = 这次保存的坏文件说明。
    #[test]
    fn settings_set_response_requires_warnings() {
        let with_warnings = r#"{
            "ok": true,
            "fingerprint": "sha256:new",
            "problems": [],
            "changed": ["providers[0].api_key"],
            "restart_required": [],
            "reload": {"ok": true, "results": []},
            "setup_mode_exited": true,
            "backup_path": "/home/u/.wing/core/config.yaml.bak",
            "warnings": ["原配置文件无法解析，其中的密钥无法保留，请重新填写"]
        }"#;
        let resp: SettingsSetResponse = serde_json::from_str(with_warnings).unwrap();
        assert!(resp.ok);
        assert_eq!(resp.warnings.len(), 1);
        assert!(resp.warnings[0].contains("密钥无法保留"));
        assert_eq!(
            resp.backup_path.as_deref(),
            Some("/home/u/.wing/core/config.yaml.bak"),
            "坏文件照常备份"
        );

        let none = r#"{
            "ok": false,
            "fingerprint": "sha256:cur",
            "warnings": [],
            "problems": [{"path": "gateway.port", "kind": "invalid_value",
                          "message": "端口被占用", "hint": null}]
        }"#;
        let resp: SettingsSetResponse = serde_json::from_str(none).unwrap();
        assert!(!resp.ok);
        assert!(resp.warnings.is_empty(), "空表 = 没有说明");
        assert!(resp.changed.is_empty());
        assert!(resp.reload.is_none());

        // 缺键是协议错误：它不等于「没有说明」，空表才是。
        let missing = none.replace(r#""warnings": [],"#, "");
        assert!(serde_json::from_str::<SettingsSetResponse>(&missing).is_err());
    }

    #[test]
    fn settings_get_response_masks_secrets_and_keeps_the_null_marker() {
        let json = r#"{
            "values": {
                "providers": [{"name": "default", "api_key": null, "models": ["ds-flash"]}],
                "gateway": {"port": 32523}
            },
            "secrets": {
                "providers[0].api_key": {"state": "set", "hint": "ab12"},
                "providers[1].api_key": {"state": "empty", "hint": null},
                "providers[2].api_key": {"state": "absent"}
            },
            "initial_template": false,
            "fingerprint": "sha256:1111",
            "problems": [{"path": "providers[0].models", "kind": "empty_list",
                          "message": "providers[0].models 不得为空",
                          "hint": "至少声明一个模型"}],
            "setup_mode": false,
            "config_path": "/home/u/.wing/core/config.yaml"
        }"#;
        let resp: SettingsGetResponse = serde_json::from_str(json).unwrap();

        assert_eq!(resp.fingerprint, "sha256:1111");
        assert!(!resp.setup_mode);
        assert_eq!(resp.config_path, "/home/u/.wing/core/config.yaml");
        // 密文叶子是 null —— "原样回传 null = 保留磁盘现值"这条契约的可判定形态
        assert!(resp.values["providers"][0]["api_key"].is_null());
        assert_eq!(resp.values["gateway"]["port"], json!(32523));
        assert_eq!(resp.secrets.len(), 3);
        assert_eq!(
            resp.secrets["providers[0].api_key"].state,
            SecretPresence::Set
        );
        assert_eq!(
            resp.secrets["providers[0].api_key"].hint.as_deref(),
            Some("ab12")
        );
        assert_eq!(
            resp.secrets["providers[1].api_key"].state,
            SecretPresence::Empty
        );
        assert_eq!(resp.secrets["providers[1].api_key"].hint, None);
        assert_eq!(
            resp.secrets["providers[2].api_key"].state,
            SecretPresence::Absent
        );
        assert_eq!(resp.problems.len(), 1);
        assert_eq!(
            resp.problems[0].path.as_deref(),
            Some("providers[0].models")
        );
        assert_eq!(resp.problems[0].kind, "empty_list");
        assert_eq!(resp.problems[0].hint.as_deref(), Some("至少声明一个模型"));
    }

    #[test]
    fn status_and_set_responses_tolerate_the_minimal_shapes() {
        // status：只有必填键；fingerprint 缺席 = None（新网关才有指纹）
        let status: SettingsStatusResponse =
            serde_json::from_str(r#"{"valid": false, "setup_mode": true}"#).unwrap();
        assert!(!status.valid && status.setup_mode);
        assert!(status.problems.is_empty());
        assert!(status.fingerprint.is_none());

        // 保存失败：HTTP 200 + ok=false + problems；文档级问题的 path 为 null
        let resp: SettingsSetResponse = serde_json::from_str(
            r#"{
                "ok": false,
                "fingerprint": "sha256:2222",
                "warnings": [],
                "problems": [{"path": null, "kind": "parse_error", "message": "YAML 语法错"}]
            }"#,
        )
        .unwrap();
        assert!(!resp.ok);
        assert_eq!(resp.problems[0].path, None);
        assert_eq!(resp.problems[0].hint, None);
        assert!(resp.changed.is_empty() && resp.restart_required.is_empty());
        assert!(resp.reload.is_none() && !resp.setup_mode_exited && resp.backup_path.is_none());

        // 保存成功：reload 复用既有 ReloadResponse 形状（name/ok/detail 逐项）
        let resp: SettingsSetResponse = serde_json::from_str(
            r#"{
                "ok": true,
                "fingerprint": "sha256:3333",
                "warnings": [],
                "changed": ["gateway.port", "providers[0].api_key"],
                "restart_required": ["gateway.port"],
                "reload": {"ok": true, "results": [
                    {"name": "config.yaml", "ok": true, "detail": "已写入"},
                    {"name": "hooks", "ok": true, "detail": null}]},
                "setup_mode_exited": false,
                "backup_path": "/home/u/.wing/core/config.yaml.bak"
            }"#,
        )
        .unwrap();
        assert!(resp.ok && !resp.setup_mode_exited);
        assert_eq!(
            resp.changed,
            vec![
                "gateway.port".to_string(),
                "providers[0].api_key".to_string()
            ]
        );
        assert_eq!(resp.restart_required, vec!["gateway.port".to_string()]);
        let reload = resp.reload.expect("reload 必须复用 ReloadResponse");
        assert!(reload.ok);
        assert_eq!(reload.results[0].name, "config.yaml");
        assert_eq!(reload.results[1].detail, None);
        assert_eq!(
            resp.backup_path.as_deref(),
            Some("/home/u/.wing/core/config.yaml.bak")
        );
    }

    #[test]
    fn settings_set_request_serializes_base_explicitly() {
        let req = SettingsSetRequest {
            base: Some("sha256:abc".into()),
            document: json!({"gateway": {"port": 32523}}),
        };
        assert_eq!(
            serde_json::to_value(&req).unwrap(),
            json!({"base": "sha256:abc", "document": {"gateway": {"port": 32523}}})
        );

        // 固定客户端的序列化选择，base=None 显式写成 null。
        let forced = SettingsSetRequest {
            base: None,
            document: json!({}),
        };
        assert_eq!(
            serde_json::to_string(&forced).unwrap(),
            r#"{"base":null,"document":{}}"#
        );
    }

    /// `rows[]` 是**扁平**行：`key` / `label` / `parent_session_id` 与 11 个度量同层。
    /// 反过来序列化也必须还原成同一个扁平对象（`--json` 是端点响应的原样转发）。
    #[test]
    fn usage_row_is_flat_on_the_wire_and_round_trips() {
        let wire = serde_json::json!({
            "key": "2026-10-23",
            "label": null,
            "parent_session_id": null,
            "sessions": 6,
            "user_messages": 34,
            "human_messages": 21,
            "llm_calls": 156,
            "tool_calls": 210,
            "tool_errors": 2,
            "prompt_tokens": 1_200_000,
            "completion_tokens": 45_600,
            "cached_tokens": 936_000,
            "llm_time_ms": 6_000_000,
            "tool_time_ms": 340_000
        });
        let row: UsageRow = serde_json::from_value(wire.clone()).unwrap();
        assert_eq!(row.key, "2026-10-23");
        assert_eq!(row.measures.tool_errors, 2);
        assert_eq!(row.measures.human_messages, 21);
        assert_eq!(row.measures.cached_tokens, 936_000);
        assert_eq!(row.measures.work_time_ms(), 6_340_000);
        assert_eq!(serde_json::to_value(&row).unwrap(), wire, "扁平来、扁平去");
    }

    /// 缺席的度量键 = 0（部分维度）；`data_since` 缺席 = None。
    #[test]
    fn usage_measures_default_to_zero_and_data_since_is_optional() {
        let resp: UsageResponse =
            serde_json::from_str(r#"{"range":{"since":"2026-08-03","until":"2026-10-23"}}"#)
                .unwrap();
        assert_eq!(resp.totals, UsageMeasures::default());
        assert_eq!(resp.range.data_since, None);
        assert!(resp.rows.is_empty());
        assert!(!resp.truncated);

        let busy = UsageMeasures {
            prompt_tokens: 10,
            completion_tokens: 6,
            ..UsageMeasures::default()
        };
        assert_eq!(busy.tokens(), 16);
        assert!(busy.has_flow());
        assert!(!UsageMeasures::default().has_flow(), "全零 = 没有流水");
    }
}
