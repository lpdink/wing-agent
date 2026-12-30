//! `SessionHub` — ACP 会话表 + 网关事件泵/分流 + prompt 串行化。
//!
//! # 为什么 WS 客户端住在事件泵任务里
//!
//! [`GatewayClient`] 不可 Clone，收事件要 `&mut self`（`recv_event`）、发消息只要 `&self`
//! （`send_message`）——把引用散给多处会立刻撞上借用冲突。方案：**连接本体 move 进泵任务**，
//! 泵里 `tokio::select!` 同时等「WS 事件」与「出站命令」；hub 其余部分只拿一个
//! `mpsc::Sender<ClientRequest>`。（`select!` 在进入分支体前 drop 其余分支的 future，所以分支体里
//! 可以对同一连接做共享借用——这是本设计的编译期前提。）
//!
//! # 事件分流
//!
//! 同一条 WS 上的展示事件按会话直接发 `session/update`，与本地 prompt 无关。
//! 只有挂载期间的暂存帧和本地 prompt 的交互、终态走有界通道（不阻塞事件泵）。
//!
//! # prompt 串行化
//!
//! 每个会话一把 `tokio::sync::Mutex`（gate）。[`SessionHub::begin_prompt`] 先排队拿 gate（等前一轮
//! 终态），再装事件通道、投递用户消息；[`Turn`] 持有 gate guard 与事件接收端，Drop 时一并释放。
//! 同会话第二个 prompt 因此天然排队（不拒绝、不丢弃）。
//! 网关只能中断整个会话。ACP 输入排在外端长轮次之后时，取消会等到该输入提交并起轮才发送，
//! 不能撤回已排队的输入。interrupt HTTP 失败以 RPC 错误说明结果未知，避免重试误伤后续轮次。
//! 网关若继续工作，提交和输出仍按会话推送。
//!
//! # 挂载（session/load · session/resume）
//!
//! 已存在的会话经 [`SessionHub::attach_and_subscribe`] 挂载：入表（幂等）→ 取 gate → arm 事件
//! 接收端 → subscribe。**arm 必须早于 subscribe**（订阅会立刻推一份 `sync_session` 快照，晚 arm
//! 就没人接）——两条动作封在同一个方法里，顺序写不坏。[`Attached`] 的 Drop = 卸载（disarm，回到
//! 空闲语义）；[`SessionHub::close_session`] 负责回收条目与卡片记忆（幂等）。

use std::collections::HashMap;
use std::collections::HashSet;
use std::collections::VecDeque;
use std::fmt;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::Weak;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::time::Duration;

use super::mcp;
use super::media::Previews;
use super::wire::{Completion, Peer};
use agent_client_protocol::Error;
use agent_client_protocol::schema::v1::ClientCapabilities;
use agent_client_protocol::schema::v1::Implementation;
use agent_client_protocol::schema::v1::SessionId;
use agent_client_protocol::schema::v1::SessionUpdate;
use agent_client_protocol::schema::v2;
use tokio::sync::Notify;
use tokio::sync::OwnedMutexGuard;
use tokio::sync::mpsc;
use tokio::sync::watch;

use crate::gateway::GatewayClient;
use crate::protocol::ClientRequest;
use crate::protocol::FEEDBACK_WAITER_INACTIVE;
use crate::protocol::WingEvent;
use wing_api_client::GatewayClient as GatewayApiClient;
use wing_api_client::models::AgentOverride;
use wing_api_client::models::CreateSessionRequest;
use wing_api_client::models::UpdateSessionRequest;
use wing_api_client::models::WsToolCallRequest;

use super::translate::ToolCards;

/// 每会话事件通道容量。
///
/// 只缓冲挂载期事件和 prompt 控制帧，长时间的流式输出不占 prompt 的容量。
const EVENT_BUFFER: usize = 256;

/// 出站命令队列容量（prompt / Ask 应答 / 模型切换共用）。
const OUTBOUND_BUFFER: usize = 64;

/// `session/load` 等 `sync_session` 快照的预算。
///
/// 订阅 → 网关推快照是本地 HTTP + WS 的往返，正常毫秒级；窗口只用来兜「网关没推 /
/// 事件丢了」，超时以可诊断错误收口（绝不让客户端无限等）。
const SNAPSHOT_TIMEOUT: Duration = Duration::from_secs(5);

/// `session/close` 等活跃轮次收口的预算（见 [`SessionHub::close_session`]）。
const CLOSE_GRACE: Duration = Duration::from_secs(5);

/// WS 断开后的收尾窗口：等客户端关连接（或超时）再退进程。
///
/// 三段收尾的顺序是语义的一部分：1. `fail_in_flight`——让在途 prompt 的接收端立刻结束（它们随即
/// 以 JSON-RPC error 收口）；2. `drain_pending_replies`——等每个在途 prompt 的错误**入出站队列**；
/// 3. `wait_client_closed`——等客户端关连接（或本窗口耗尽）再退出。
///
/// 第 3 步不是凑数：SDK 的「有限前台」收尾不等物理写出（它的 `drain_outgoing` 只在成功路径 / 被动
/// EOF 路径等传输完成），进程随即退出会把刚入队的 error 帧一起带走——实测不等就只剩客户端那边的
/// 「连接消失」，而本步验收要求「WS 断开时所有在途 prompt 回 JSON-RPC error（可诊断）」。等客户端
/// 自己关连接是最干净的放下时机：它读到错误后大约就是这个时刻；最坏情况才走满窗口。
const DRAIN_GRACE: Duration = Duration::from_secs(3);

// ============================================================
// 错误面
// ============================================================

/// hub 层的失败（调用方负责翻译成 ACP JSON-RPC error）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HubError {
    /// 未知会话 id（客户端传来的 sessionId 本进程没建过）。
    UnknownSession(String),
    /// 网关拒绝了请求（HTTP 4xx/5xx、连接失败……）。
    Gateway(String),
    /// Only static, locally authored diagnostics may be shown in the permission client.
    Mcp(&'static str),
    /// WS 事件流已断（网关进程没了 / 连接被回收）。
    Disconnected,
    /// 有界等待超时（回放快照 / 关闭收口）；字段是给用户看的诊断。
    Timeout(String),
}

impl fmt::Display for HubError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnknownSession(id) => write!(f, "unknown session: {id}"),
            Self::Gateway(detail) => write!(f, "gateway request failed: {detail}"),
            Self::Mcp(detail) => f.write_str(detail),
            Self::Disconnected => write!(f, "gateway connection lost"),
            Self::Timeout(detail) => write!(f, "timed out: {detail}"),
        }
    }
}

impl std::error::Error for HubError {}

fn gateway_error(err: wing_api_client::ApiClientError) -> HubError {
    HubError::Gateway(err.to_string())
}

// ============================================================
// 会话条目
// ============================================================

/// 一个 wing 会话在 ACP 侧的运行态。
struct SessionEntry {
    mcp: tokio::sync::Mutex<mcp::Activation>,
    mcp_refs: Mutex<Vec<String>>,
    cancel_setup: Notify,
    id: String,
    /// prompt 串行化闸门（同会话第二个 prompt 排队等它）。
    gate: Arc<tokio::sync::Mutex<()>>,
    /// 在途轮次的「已请求取消」信号（`session/cancel` 置位，`arm_turn` 复位）。
    ///
    /// 在途 ask 靠它感知取消：interrupt 会清掉后端的 feedback waiter，迟到的客户端
    /// 应答必须丢弃（否则被网关当作新的用户消息 → 幽灵轮次 + 历史污染）。
    /// `watch` = 粘性快照 + 可等待：先查现值再等翻转，不存在丢唤醒。
    cancel: watch::Sender<bool>,
    inner: Mutex<EntryState>,
}

#[derive(Default)]
struct EntryState {
    // The routing entry exists before subscribe succeeds. Only a published activation may write.
    activation: Option<Arc<tokio::sync::Mutex<()>>>,
    /// 挂载缓存或本地 prompt 控制帧的接收口。
    events: Option<mpsc::Sender<WingEvent>>,
    /// 会话级工具卡片记忆（跨轮次）。
    tools: ToolCards,
    stream: Option<(bool, String)>,
    observed: Option<ObservedTurn>,
    /// 有一轮 **prompt** 已 armed：`session/cancel` / `close` 据此决定发不发 interrupt
    /// （挂载窗口没有后端轮次，对空闲会话 interrupt 是多余行为）。
    prompt: Option<Prompt>,
    /// 挂载时先缓冲，切换到实时投影后继续持有 gate，直到挂载响应入队。
    attach_armed: bool,
    /// `close` 已决定回收本条目（仍有在途轮次时还会在表里等它收口）。
    /// 决定先于等待落地：**之后**拿到 gate 的排队者（prompt / 挂载）一律拒绝。
    closing: bool,
    /// 模型变更中继在途：同一会话同时只有一次在中继（见 [`SessionEntry::claim_model_relay`]）。
    model_relay_in_flight: bool,
    /// 中继在途期间又收到模型变更（收尾时再跑一次，合并成「以最新状态为准」）。
    model_relay_dirty: bool,
}

struct ObservedTurn {
    request_id: String,
    last_stop: Option<String>,
}

struct Prompt {
    /// 本次 ACP 输入自身的 request_id，用于排除回显。
    origin: String,
    /// Committed / Dropped 记录整轮的 request_id，合批或 steer 时可能属于另一条输入。
    input: Input,
    /// 同批含外端输入，只转发外端的逐条确认。
    mixed: bool,
    /// 提交前到达的取消意图在提交时生效。
    cancel_pending: bool,
    // Only complete tool calls from this turn may authorize a command. Display cards are replayable.
    commands: HashMap<String, Option<String>>,
    answers: HashMap<String, String>,
    echo: Option<Vec<v2::ContentBlock>>,
    ack: Option<watch::Sender<bool>>,
}

enum Input {
    Sent,
    Queued,
    Committed(String),
    Dropped(String),
}

impl Prompt {
    fn turn_id(&self) -> Option<&str> {
        match &self.input {
            Input::Committed(id) | Input::Dropped(id) => Some(id),
            Input::Sent | Input::Queued => None,
        }
    }

    fn owns(&self, event: &WingEvent) -> bool {
        match event {
            WingEvent::Interrupted {
                dropped_request_ids,
                ..
            } => self.turn_id().is_some() || dropped_request_ids.contains(&self.origin),
            WingEvent::TurnStarted { meta } => {
                self.turn_id().is_some_and(|id| id != meta.request_id)
            }
            WingEvent::SessionHistoryRefreshed(snapshot) => {
                matches!(self.input, Input::Queued)
                    && !snapshot
                        .pending_user_messages
                        .iter()
                        .any(|input| input.origin_request_id == self.origin)
            }
            WingEvent::SyncSession(snapshot) => snapshot.agent.is_some(),
            WingEvent::AssistantTurn { .. }
            | WingEvent::Ask { .. }
            | WingEvent::AskSettled { .. }
            | WingEvent::TurnResult { .. }
            | WingEvent::Error { .. } => {
                event.request_id() == Some(self.turn_id().unwrap_or(&self.origin))
            }
            _ => false,
        }
    }
}

/// 发一条 `session/update` 通知（失败记 warn 后继续向上抛：连接坏掉时调用方收口）。
pub(super) fn send_update(
    cx: &Peer,
    session_id: &SessionId,
    update: SessionUpdate,
) -> Result<(), Error> {
    cx.update(session_id, update).map_err(|err| {
        tracing::warn!(error = %err, "acp: failed to send session/update");
        err
    })
}

impl EntryState {
    /// T3 offers a continuation when a foreign turn produces visible output. Its terminal
    /// idle must not resolve a local prompt already awaiting acceptance in the same session.
    fn observe(
        &mut self,
        peer: &Peer,
        id: &str,
        event: &WingEvent,
        visible: bool,
    ) -> Result<(), Error> {
        let Some(request) = event.request_id() else {
            return Ok(());
        };
        if self.prompt.as_ref().and_then(Prompt::turn_id) == Some(request) {
            return Ok(());
        }
        if visible
            && matches!(
                event,
                WingEvent::UserMessageCommitted { .. }
                    | WingEvent::Text { .. }
                    | WingEvent::Reasoning { .. }
                    | WingEvent::ToolCall { .. }
                    | WingEvent::ToolCallStream { .. }
                    | WingEvent::ToolCallResult { .. }
            )
            && self
                .observed
                .as_ref()
                .is_none_or(|turn| turn.request_id != request)
        {
            self.observed = Some(ObservedTurn {
                request_id: request.to_owned(),
                last_stop: None,
            });
        }
        if let Some(turn) = &mut self.observed
            && turn.request_id == request
        {
            if let WingEvent::AssistantTurn { stop_reason, .. } = event {
                turn.last_stop = stop_reason.clone();
            }
            if let Some(outcome) = Completion::from_event(event, turn.last_stop.as_deref()) {
                self.observed = None;
                if self.prompt.is_none() {
                    peer.finish(id, outcome)?;
                }
            }
        }
        Ok(())
    }

    fn publish(&mut self, cx: &Peer, id: &str, event: &WingEvent) -> Result<(), Error> {
        let updates = match event {
            // 混合批次无法从提交正文中按身份拆分，改用紧随其后的逐输入确认。
            WingEvent::UserMessageAccepted {
                origin_request_id,
                content,
                ..
            } if self
                .prompt
                .as_ref()
                .is_some_and(|p| p.mixed && p.origin != *origin_request_id) =>
            {
                super::translate::user_chunk(content)
            }
            _ => self.tools.apply(event),
        };
        if cx.v2 {
            self.observe(cx, id, event, !updates.is_empty())?;
        }
        if matches!(
            event,
            WingEvent::AssistantTurn { .. }
                | WingEvent::UserMessageCommitted { .. }
                | WingEvent::TurnStarted { .. }
        ) {
            self.stream = None;
        }
        for mut update in updates {
            if cx.v2 {
                let thought = matches!(update, SessionUpdate::AgentThoughtChunk(_));
                match &mut update {
                    SessionUpdate::AgentMessageChunk(chunk)
                    | SessionUpdate::AgentThoughtChunk(chunk) => {
                        if self.stream.as_ref().is_none_or(|(old, _)| *old != thought) {
                            self.stream = Some((thought, crate::protocol::generate_request_id()));
                        }
                        chunk.message_id =
                            Some(self.stream.as_ref().expect("assigned").1.clone().into());
                    }
                    SessionUpdate::UserMessageChunk(chunk) => {
                        let key = match event {
                            WingEvent::UserMessageCommitted { message_uuid, .. } => {
                                message_uuid.clone()
                            }
                            _ => crate::protocol::generate_request_id(),
                        };
                        chunk.message_id = Some(key.into());
                    }
                    _ => {}
                }
            }
            send_update(cx, &SessionId::new(id), update)?;
        }
        Ok(())
    }
}

impl SessionEntry {
    fn new(id: &str) -> Self {
        Self {
            id: id.to_string(),
            mcp: Default::default(),
            mcp_refs: Mutex::new(Vec::new()),
            cancel_setup: Notify::new(),
            gate: Arc::new(tokio::sync::Mutex::new(())),
            cancel: watch::channel(false).0,
            inner: Mutex::new(EntryState::default()),
        }
    }

    /// 装上事件通道（调用方已持有 gate；armed 标记由 [`SessionEntry::arm_turn`] /
    /// [`SessionEntry::arm_attached`] 各自置位）。
    fn install_events(state: &mut EntryState) -> mpsc::Receiver<WingEvent> {
        let (tx, rx) = mpsc::channel(EVENT_BUFFER);
        state.events = Some(tx);
        rx
    }

    /// 装上一轮 **prompt** 的事件通道并置位 `prompt`（调用方已持有 gate）。
    ///
    /// `close` 已决定回收本条目 → `None`（不 arm）。检查与置位在同一把锁上：`mark_closing`
    /// 与 arm 串行化，「复查通过 → 决定落地 → 还是 arm 了」的窗口没有缝。
    ///
    /// 同时复位「已请求取消」信号：新一轮从「未取消」开始（复位与 arm 同锁，取消不会被
    /// 带到新轮次；更早的 `session/cancel` 已被 `request_cancel` 的 `prompt` 判据挡在
    /// 轮次之外）。
    #[cfg(test)]
    fn arm_turn(&self, origin: String) -> Option<mpsc::Receiver<WingEvent>> {
        self.arm_prompt(origin, None)
    }

    fn arm_prompt(
        &self,
        origin: String,
        echo: Option<Vec<v2::ContentBlock>>,
    ) -> Option<mpsc::Receiver<WingEvent>> {
        let mut state = self.inner.lock().expect("entry mutex poisoned");
        if state.closing {
            return None;
        }
        self.cancel.send_replace(false);
        let rx = Self::install_events(&mut state);
        state.prompt = Some(Prompt {
            origin,
            input: Input::Sent,
            mixed: false,
            cancel_pending: false,
            commands: HashMap::new(),
            answers: HashMap::new(),
            echo,
            ack: None,
        });
        Some(rx)
    }

    /// interrupt 作用于整个会话。排队时只记取消，等输入真正加入轮次才打断。
    fn signal_cancel_if_armed(&self) {
        let mut state = self.inner.lock().expect("entry mutex poisoned");
        if let Some(prompt) = &mut state.prompt {
            prompt.cancel_pending = true;
            self.cancel_setup.notify_waiters();
            if matches!(prompt.input, Input::Committed(_)) {
                self.cancel.send_replace(true);
            }
        }
    }

    /// 落「本条目正在关闭」标记（`close_session` 在有界等待之前调用）。
    fn mark_closing(&self) -> bool {
        let mut state = self.inner.lock().expect("entry mutex poisoned");
        self.cancel_setup.notify_waiters();
        !std::mem::replace(&mut state.closing, true)
    }

    /// 本条目是否已被 `close` 决定回收（单测观察 `mark_closing` 的时序；生产路径不看这里
    /// ——arm 在同一把锁上直接查 `state.closing`）。
    fn is_closing(&self) -> bool {
        self.inner.lock().expect("entry mutex poisoned").closing
    }

    /// 装上一次**挂载**的事件通道并置位 `attach_armed`（调用方已持有 gate）。
    ///
    /// `close` 已决定回收本条目 → `None`（同 [`SessionEntry::arm_turn`]，检查与置位同锁）。
    fn arm_attached(&self) -> Option<mpsc::Receiver<WingEvent>> {
        let mut state = self.inner.lock().expect("entry mutex poisoned");
        if state.closing {
            return None;
        }
        let rx = Self::install_events(&mut state);
        state.attach_armed = true;
        Some(rx)
    }

    /// 卸下通道、清 armed 标记（轮次 / 挂载收口；Drop 与回收路径也走这里）。
    fn disarm(&self) {
        let mut state = self.inner.lock().expect("entry mutex poisoned");
        state.events = None;
        if let Some(prompt) = state.prompt.take()
            && let Some(ack) = prompt.ack
        {
            let _ = ack.send(true);
        }
        state.attach_armed = false;
    }

    /// 是否有**在途轮次**（`request_cancel` 的判据；挂载期不算）。
    fn has_turn_in_flight(&self) -> bool {
        self.inner
            .lock()
            .expect("entry mutex poisoned")
            .prompt
            .is_some()
    }

    #[cfg(test)]
    fn is_armed(&self) -> bool {
        let state = self.inner.lock().expect("entry mutex poisoned");
        state.events.is_some()
    }

    #[cfg(test)]
    fn deliver(&self, event: WingEvent) -> bool {
        let state = self.inner.lock().expect("entry mutex poisoned");
        self.enqueue(&state, event)
    }

    fn enqueue(&self, state: &EntryState, event: WingEvent) -> bool {
        let Some(sender) = &state.events else {
            return false;
        };
        match sender.try_send(event) {
            Ok(()) => true,
            Err(mpsc::error::TrySendError::Full(event)) => {
                tracing::warn!(
                    session_id = %self.id,
                    event_type = event.event_type(),
                    "acp: event dropped (session event buffer full)"
                );
                false
            }
            Err(mpsc::error::TrySendError::Closed(_)) => false,
        }
    }

    fn dispatch(&self, hub: &Arc<SessionHub>, event: WingEvent) {
        let mut state = self.inner.lock().expect("entry mutex poisoned");
        if matches!(
            event,
            WingEvent::UserMessageCommitted { .. } | WingEvent::AssistantTurn { .. }
        ) {
            state.stream = None;
        }
        if state.attach_armed {
            if !self.enqueue(&state, event) {
                // 只终止本次挂载，其他会话仍能使用同一个 WS。
                state.events = None;
            }
            return;
        }
        if let Some(prompt) = &mut state.prompt {
            match &event {
                WingEvent::UserMessageQueued { message, .. } => {
                    if message.origin_request_id == prompt.origin {
                        prompt.input = Input::Queued;
                    }
                    return;
                }
                WingEvent::UserMessageCommitted {
                    message_uuid,
                    media,
                    origin_request_ids,
                    meta,
                    ..
                } => {
                    let local = origin_request_ids.contains(&prompt.origin);
                    prompt.mixed = local && origin_request_ids.len() > 1;
                    if local {
                        prompt.input = Input::Committed(meta.request_id.clone());
                        if prompt.echo.is_some() && prompt.ack.is_none() {
                            let (ack, receiver) = watch::channel(false);
                            prompt.ack = Some(ack);
                            hub.mcp.register_ack_barrier(receiver);
                        }
                        if prompt.cancel_pending {
                            self.cancel.send_replace(true);
                        }
                        if prompt.mixed
                            && !media.is_empty()
                            && let Some(peer) = hub.client_connection()
                        {
                            // accepted strips media. T3 consumes the local echo ID and ignores further user chunks.
                            let labels = media
                                .iter()
                                .enumerate()
                                .map(|(i, image)| super::media::label(i, image))
                                .collect::<Vec<_>>()
                                .join("\n");
                            if peer.mixed_images(&self.id, labels).is_err() {
                                hub.mark_stream_dead();
                            }
                        }
                        // v2 echoes the original blocks at commit, before any subsequent output.
                        if let Some(echo) = prompt.echo.take()
                            && let Some(peer) = hub.client_connection()
                            && (peer.accepted(&self.id, message_uuid, echo).is_err()
                                || !self.enqueue(&state, event))
                        {
                            hub.mark_stream_dead();
                        }
                        state.observed = None;
                        return;
                    }
                }
                WingEvent::UserMessagesDropped {
                    origin_request_ids,
                    meta,
                } if origin_request_ids.contains(&prompt.origin) => {
                    // 提交失败的合批，随后的失败终态沿用首条输入的 request_id。
                    prompt.input = Input::Dropped(meta.request_id.clone());
                }
                WingEvent::ToolCall {
                    tool_call_id,
                    tool_name,
                    tool_args,
                    meta,
                } if prompt.turn_id() == Some(&meta.request_id) && tool_name == "Bash" => {
                    prompt
                        .commands
                        .entry(tool_call_id.clone())
                        .and_modify(|command| *command = None)
                        .or_insert_with(|| tool_args["command"].as_str().map(str::to_owned));
                }
                WingEvent::ToolCallResult {
                    tool_call_id, meta, ..
                } if prompt.turn_id() == Some(&meta.request_id) => {
                    prompt.commands.remove(tool_call_id);
                }
                WingEvent::Error { meta, .. } if prompt.answers.contains_key(&meta.request_id) => {
                    // A directed send can fail after delivered, before ask_settled.
                    if !self.enqueue(&state, event) {
                        hub.mark_stream_dead();
                    }
                    return;
                }
                _ if prompt.owns(&event) => {
                    if let WingEvent::AskSettled { tool_call_id, .. } = &event {
                        prompt.answers.retain(|_, tool| tool != tool_call_id);
                    }
                    if matches!(
                        event,
                        WingEvent::TurnResult { .. }
                            | WingEvent::Error { .. }
                            | WingEvent::SessionHistoryRefreshed(_)
                            | WingEvent::TurnStarted { .. }
                    ) {
                        state.prompt = None;
                    }
                    if !self.enqueue(&state, event) {
                        hub.mark_stream_dead();
                    }
                    return;
                }
                _ => {}
            }
        }
        if !state.closing
            && let Some(cx) = hub.client_connection()
        {
            if state.publish(&cx, &self.id, &event).is_err() {
                hub.mark_stream_dead();
                return;
            }
            // Publish text and status immediately. Read media on the owning turn, outside the WS pump.
            if let WingEvent::ToolCallResult {
                tool_media, meta, ..
            } = &event
                && !tool_media.is_empty()
                && state.prompt.as_ref().and_then(Prompt::turn_id) == Some(meta.request_id.as_str())
                && !self.enqueue(&state, event)
            {
                hub.mark_stream_dead();
            }
        }
    }

    /// 模型变更中继的去重/合并协议（见 `Self::relay_model_change`）：
    /// 返回 true = 现在没有在途中继，调用方**负责跑一次**；false = 已有在途，
    /// 本次变更被记成「积压」（收尾时由 [`SessionEntry::finish_model_relay`] 再跑一次）。
    fn claim_model_relay(&self) -> bool {
        let mut state = self.inner.lock().expect("entry mutex poisoned");
        if state.closing {
            return false;
        }
        if state.model_relay_in_flight {
            state.model_relay_dirty = true;
            false
        } else {
            state.model_relay_in_flight = true;
            true
        }
    }

    /// 中继绑定原条目。挂载尚未完成时先等客户端认识该会话，关闭后不再发送。
    async fn relay_model_change(&self, hub: &SessionHub) {
        if self
            .inner
            .lock()
            .expect("entry mutex poisoned")
            .attach_armed
        {
            drop(self.gate.lock().await);
        }
        loop {
            if let Some(cx) = hub.client_connection() {
                match super::model::options_for(hub, &self.id).await {
                    Ok(options) => {
                        let state = self.inner.lock().expect("entry mutex poisoned");
                        if !state.closing
                            && let Some(update) = super::model::config_option_update(options)
                        {
                            let _ = send_update(&cx, &SessionId::new(self.id.as_str()), update);
                        }
                    }
                    Err(err) => {
                        tracing::warn!(session_id = %self.id, error = %err, "acp: model change relay failed")
                    }
                }
            }
            if !self.finish_model_relay() {
                return;
            }
        }
    }

    /// 中继收尾：期间又收到变更 → true（调用方再跑一次，重取权威状态）；否则清在途标记。
    fn finish_model_relay(&self) -> bool {
        let mut state = self.inner.lock().expect("entry mutex poisoned");
        if state.model_relay_dirty {
            state.model_relay_dirty = false;
            true
        } else {
            state.model_relay_in_flight = false;
            false
        }
    }

    #[cfg(test)]
    fn updates_for(&self, event: &WingEvent) -> Vec<SessionUpdate> {
        let mut state = self.inner.lock().expect("entry mutex poisoned");
        state.tools.apply(event)
    }

    /// 历史回放投影：`sync_session` 快照 → update 序列（持锁期间不许 await）。
    ///
    /// 投影写进**本会话的同一份**卡片记忆：回放建好的卡片，后续实时
    /// `diff_content` / `tool_call_stream` 能继续锚定（见 `translate::replay`）。
    fn replay_updates(&self, snapshot: &WingEvent) -> Vec<SessionUpdate> {
        let mut state = self.inner.lock().expect("entry mutex poisoned");
        super::translate::replay::replay_updates(&mut state.tools, snapshot)
    }
}

// ============================================================
// 会话 hub
// ============================================================

/// 会话表 + 出站队列 + WS 事件泵的持有者。
///
/// 公开面，按用途分组：
///
/// | 用途 | 用到的入口 |
/// |------|-----------|
/// | Ask 能力门控 | [`SessionHub::elicitation_form_supported`] / [`SessionHub::downgrade_elicitation`]；应答经 `Turn::answer_ask`（三径见 `ask.rs`） |
/// | 模型变更中继 | [`SessionHub::register_client_connection`] / [`SessionHub::client_connection`]（中继的出站）；模型切换本身走 `http.update_session`，触发点在 [`SessionHub::dispatch`] |
/// | load/resume 挂载 + 回收 | [`SessionHub::attach_and_subscribe`] / [`SessionHub::close_session`] |
/// | 会话查询 | [`SessionHub::knows`]（列表走 `http.list_sessions`） |
pub struct SessionHub {
    pub(super) mcp: Arc<mcp::Host>,
    /// 网关 HTTP 客户端（建会话 / 订阅 / interrupt；update/list/load 也用它）。
    pub(crate) http: GatewayApiClient,
    /// 本进程在网关侧的 client_id（订阅与事件路由的钥匙）。
    client_id: String,
    /// 出站命令队列（唯一写口是 WS 泵）。
    outbound: mpsc::Sender<ClientRequest>,
    /// WS 事件流终止信号（`true` = 收尾已完成，前台 future 可以退出了）。
    closed: watch::Sender<bool>,
    closed_rx: watch::Receiver<bool>,
    /// 在途 prompt 响应计数（WS 断开的收尾窗口用）。
    pending: Arc<PendingReplies>,
    /// 客户端关连接信号（收尾窗口的提前退出条件）。
    client_closed: Arc<ClientClosed>,
    /// 事件流已死（粘性）：WS 泵退出前置位，此后任何新 turn 一律立刻失败
    /// （见 [`SessionHub::begin_prompt`]——绝不 arm 一个「没人投递」的 turn）。
    stream_dead: AtomicBool,
    /// 「事件流已死」的唤醒信号（与 `stream_dead` 配对：先登记再复查，见
    /// [`SessionHub::stream_dead`]）。
    stream_dead_notify: Notify,
    /// ACP 客户端连接句柄（`agent::serve` 的 `connect_with` 注册）。
    ///
    /// 模型变更中继从**事件分流**路径发 `config_option_update`——那条路径没有 handler
    /// 的 `cx`，所以连接得在 hub 里留一份。一个进程只服务一个 ACP 连接（stdio 传输性质），
    /// 一份就够（同一前提）。
    client: Mutex<Option<Peer>>,
    state: Mutex<HubState>,
}

#[derive(Default)]
struct HubState {
    sessions: HashMap<String, Arc<SessionEntry>>,
    /// `initialize` 声明的客户端能力（elicitation / fs / terminal 的门控）。
    client_capabilities: ClientCapabilities,
    /// `elicitation/create` 被客户端回 `-32601`（粘性）：本进程内不再发 elicitation
    /// （见 [`SessionHub::downgrade_elicitation`]）。
    elicitation_unsupported: bool,
}

impl SessionHub {
    /// 建立 hub 并启动 WS 事件泵。
    ///
    /// 泵持有连接本体的**弱引用**（防循环引用）：hub 被丢弃 → 出站 channel 关闭 →
    /// 泵退出。
    pub fn start(ws: GatewayClient, http: GatewayApiClient, client_id: String) -> Arc<Self> {
        let (hub, outbound_rx) = Self::new_unstarted(http, client_id);
        tokio::spawn(pump(ws, Arc::downgrade(&hub), outbound_rx));
        hub
    }

    /// 建 hub 但**不**启动 WS 泵，返回（hub, 出站接收端）。
    ///
    /// 生产路径由 [`SessionHub::start`] 立刻把接收端交给泵；单测直接建 hub 时会自己
    /// 持有它（保持存活 = 出站发送仍会成功，从而把「因队列关闭而失败」与「因事件流已死
    /// 而失败」两条路径区分开）。
    fn new_unstarted(
        http: GatewayApiClient,
        client_id: String,
    ) -> (Arc<Self>, mpsc::Receiver<ClientRequest>) {
        let (outbound, outbound_rx) = mpsc::channel(OUTBOUND_BUFFER);
        let (closed, closed_rx) = watch::channel(false);
        let mcp = mcp::Host::new(http.clone(), client_id.clone());
        let hub = Arc::new(Self {
            mcp,
            http,
            client_id,
            outbound,
            closed,
            closed_rx,
            pending: Arc::new(PendingReplies::default()),
            client_closed: Arc::new(ClientClosed::default()),
            stream_dead: AtomicBool::new(false),
            stream_dead_notify: Notify::new(),
            client: Mutex::new(None),
            state: Mutex::new(HubState::default()),
        });
        (hub, outbound_rx)
    }

    /// 记录 `initialize` 的客户端能力与身份（据此决定 elicitation 走不走）。
    pub fn register_client(&self, capabilities: ClientCapabilities, info: Option<Implementation>) {
        let mut state = self.state.lock().expect("hub mutex poisoned");
        tracing::debug!(
            client = info.as_ref().map(|i| i.name.clone()).unwrap_or_default(),
            version = info.as_ref().map(|i| i.version.clone()).unwrap_or_default(),
            "acp: client registered"
        );
        state.client_capabilities = capabilities;
    }

    /// 客户端声明的能力（未 initialize 时是默认值 = 全不支持）。
    pub fn client_capabilities(&self) -> ClientCapabilities {
        self.state
            .lock()
            .expect("hub mutex poisoned")
            .client_capabilities
            .clone()
    }

    /// 注册 ACP 客户端连接（`agent::serve` 在 `connect_with` 里调用；重复注册覆盖）。
    ///
    /// 只在**事件分流**路径里用：模型变更中继要从 `dispatch` 发
    /// `config_option_update`，而那里没有 handler 的 `cx`（见 [`SessionHub::client_connection`]）。
    pub(super) fn register_client_connection(&self, client: Peer) {
        *self.client.lock().expect("hub mutex poisoned") = Some(client);
    }

    pub(super) fn note_mcp_change(&self, params: serde_json::Value) {
        if let Some(key) = self.mcp.notify(&params) {
            self.mcp.trigger_refresh(key);
        }
    }

    async fn sync_session_mcp_refs(
        &self,
        entry: &Arc<SessionEntry>,
        mut new_refs: Vec<String>,
    ) -> Result<(), &'static str> {
        new_refs.sort();
        new_refs.dedup();
        let old = entry.mcp_refs.lock().unwrap().clone();
        if old == new_refs {
            return Ok(());
        }
        let old_set = old.iter().cloned().collect::<HashSet<_>>();
        let new_set = new_refs.iter().cloned().collect::<HashSet<_>>();
        let added = new_refs
            .iter()
            .filter(|reference| !old_set.contains(*reference))
            .cloned()
            .collect::<Vec<_>>();
        let removed = old
            .iter()
            .filter(|reference| !new_set.contains(*reference))
            .cloned()
            .collect::<Vec<_>>();
        if !added.is_empty() || !removed.is_empty() {
            let request = UpdateSessionRequest {
                session_id: entry.id.clone(),
                tools_add: (!added.is_empty()).then_some(added),
                tools_remove: (!removed.is_empty()).then_some(removed),
                ..Default::default()
            };
            self.http.update_session(&request).await.map_err(|err| {
                super::wire::gateway_diagnostic("/api/session/update", &err);
                "Could not update the session tool selection. Check Wing before retrying."
            })?;
        }
        *entry.mcp_refs.lock().unwrap() = new_refs;
        Ok(())
    }

    /// 客户端连接句柄（未注册时为 None）。
    ///
    /// 一个进程只服务一个 ACP 连接：这一份是全部。`initialize` 之前的 `session/new` 不可能
    /// 发生（协议先 initialize），所以注册时机不构成竞态。
    pub(super) fn client_connection(&self) -> Option<Peer> {
        self.client.lock().expect("hub mutex poisoned").clone()
    }

    /// 客户端是否可用 `elicitation/create`（form 模式）—— Ask 的门控。
    ///
    /// 判据 = `initialize` 声明了 `clientCapabilities.elicitation.form`，且本进程尚未
    /// 因 `-32601` 降级（[`SessionHub::downgrade_elicitation`]）。
    pub fn elicitation_form_supported(&self) -> bool {
        let state = self.state.lock().expect("hub mutex poisoned");
        !state.elicitation_unsupported
            && state
                .client_capabilities
                .elicitation
                .as_ref()
                .is_some_and(|elicitation| elicitation.form.is_some())
    }

    /// `elicitation/create` 被客户端回 `-32601`：**粘性**降级（本进程内不再发 elicitation，
    /// Ask 一律走回退路径）。
    ///
    /// 一个进程只服务一个 ACP 连接，所以「进程级 = 连接级 = 客户端级」；粘性是刻意的——
    /// 客户端不实现该方法就不会中途学会（omnigent 即此类）。
    pub fn downgrade_elicitation(&self) {
        let mut state = self.state.lock().expect("hub mutex poisoned");
        if !state.elicitation_unsupported {
            state.elicitation_unsupported = true;
            tracing::info!(
                "acp: client replied method-not-found to elicitation/create; falling back to per-question permissions"
            );
        }
    }

    /// 建会话后先入表再订阅，响应前到达的帧由挂载句柄暂存。
    pub async fn new_session(&self, params: NewSessionParams) -> Result<Attached, HubError> {
        // 事件流已死 = 这个进程再也递不出 `session/update`：不签发病入膏肓的会话，
        // 直接以可诊断错误回绝（进程本身正在收尾）。
        if self.stream_dead.load(Ordering::SeqCst) {
            return Err(HubError::Disconnected);
        }
        let request = CreateSessionRequest {
            template_name: params.defaults.agent,
            workspace: Some(params.workspace.to_string_lossy().to_string()),
            // 模板或全局配置可能默认开启 YOLO。ACP 新会话始终逐次请求授权。
            agent: Some(AgentOverride {
                model_id: params.defaults.model,
                effort: params.defaults.effort,
                tools: params
                    .defaults
                    .tools
                    .as_deref()
                    .map(crate::cmd::args::parse_tool_list),
                max_turns: params.defaults.max_turns,
                yolo: Some(false),
                ..Default::default()
            }),
            thinking: None,
            backend: None,
            tags: None,
            // ACP 的 `session/new` 没有标题位置：名字由首条用户消息自动命名。
            title: None,
            // ACP 的 `session/new` 没有客户端指定 id 的位置：由网关铸 id，原样回给客户端
            // 作 ACP sessionId（`--session-id` 那套 create-or-adopt 是 CLI 用法）。
            session_id: None,
            // 血缘（软信号）：本进程被 agent 拉起时（env 里有 `WING_SESSION_ID`）
            // 记下创建者。
            parent_session_id: crate::cmd::common::session_id_from_env(),
        };
        let created = self
            .http
            .create_session(&request)
            .await
            .map_err(gateway_error)?;
        self.attach_and_subscribe(&created.session_id, false).await
    }

    #[cfg(test)]
    fn register(&self, session_id: &str) -> Arc<SessionEntry> {
        self.entry_or_register(session_id).0
    }

    fn entry(&self, session_id: &str) -> Result<Arc<SessionEntry>, HubError> {
        self.state
            .lock()
            .expect("hub mutex poisoned")
            .sessions
            .get(session_id)
            .cloned()
            .ok_or_else(|| HubError::UnknownSession(session_id.to_string()))
    }

    pub(super) fn activation(&self, id: &str) -> Result<Activation, Error> {
        let entry = self.entry(id).map_err(|_| inactive())?;
        let token = entry
            .inner
            .lock()
            .expect("entry mutex poisoned")
            .activation
            .clone()
            .ok_or_else(inactive)?;
        Ok(Activation { entry, token })
    }

    /// 是否认识该会话（`session/cancel` 等通知的静默忽略判据）。
    pub fn knows(&self, session_id: &str) -> bool {
        self.state
            .lock()
            .expect("hub mutex poisoned")
            .sessions
            .contains_key(session_id)
    }

    /// 取得会话的 prompt 执行权并投递用户消息。
    ///
    /// 同会话串行化：拿 gate 会排队等前一轮终态（这是「每会话至多一个在途 prompt」的
    /// 实现）；排队期间客户端断开 / 进程收尾时任务被 drop，guard 随 [`Turn`] 一起释放，
    /// 不会有人卡死。
    #[cfg(test)]
    pub async fn begin_turn(&self, session_id: &str, text: &str) -> Result<Turn, HubError> {
        let turn = self.begin_prompt(session_id, None).await?;
        assert!(turn.submit(self, text.to_owned()).await?);
        Ok(turn)
    }

    pub(super) async fn begin_prompt(
        &self,
        session_id: &str,
        echo: Option<Vec<v2::ContentBlock>>,
    ) -> Result<Turn, HubError> {
        let entry = self.entry(session_id)?;
        let gate = Arc::clone(&entry.gate).lock_owned().await;
        // 拿到 gate 之后再复查条目仍在表内（见 [`SessionHub::is_current_entry`]）；
        // 「close 已决定回收」由 arm 在同一把锁上拒绝。
        if !self.is_current_entry(session_id, &entry) {
            return Err(HubError::UnknownSession(session_id.to_string()));
        }
        // 拿到 gate 之后、arm 之前检查 WS 事件流是否已经死了：专门收「同会话排队中的 prompt」——
        // `fail_in_flight` 只收得掉已 armed 的条目，排队者会在前一轮还回 gate 后重新 arm（泵还没退出、
        // send 会成功 → 永远等不到事件）。粘性标记让这种 turn 根本不会被 arm。
        if self.stream_dead.load(Ordering::SeqCst) {
            return Err(HubError::Disconnected);
        }
        let request_id = crate::protocol::generate_request_id();
        let awaiting_ack = echo.is_some();
        let Some(rx) = entry.arm_prompt(request_id.clone(), echo) else {
            // `close` 已决定回收（与 arm 同锁看到的决定）：消息不投递。
            return Err(HubError::UnknownSession(session_id.to_string()));
        };
        // 订阅「已请求取消」：arm 之后订阅，中间的取消不会丢（watch 保存当前值）。
        let cancelled = entry.cancel.subscribe();
        let turn = Turn {
            session_id: session_id.to_string(),
            entry: Arc::clone(&entry),
            outbound: self.outbound.clone(),
            rx,
            cancelled,
            origin: request_id,
            awaiting_ack,
            interrupt_sent: false,
            deferred: VecDeque::new(),
            _gate: gate,
        };
        Ok(turn)
    }

    /// 请求取消当前轮次：异步触发网关 interrupt。
    ///
    /// 只有会话确实有**在途 prompt** 时才发起 HTTP interrupt——空闲期发会把网关的
    /// `interrupted` 广播留给下一个 prompt，等于凭空把它打回 cancelled。挂载窗口
    /// （`session/load` / `session/resume`）同样没有后端轮次，也不发。
    /// 网关随后广播 `interrupted`，在途 [`Turn`] 收到即以 `cancelled` 收口
    /// （`session/cancel` 必回 `stopReason: "cancelled"`）。
    pub fn request_cancel(self: &Arc<Self>, session_id: &str) {
        let Ok(entry) = self.entry(session_id) else {
            tracing::debug!(session_id, "acp: cancel for an unknown session; ignored");
            return;
        };
        // 先置位「已请求取消」（在途 ask 的等待据此收口、丢弃迟到应答）：interrupt
        // 一到后端就会清掉 feedback waiter，等到 HTTP 返回再置位就晚了。检查与置位原子，
        // 且无在途轮次直接忽略（空闲期的 interrupt 会把 `interrupted` 广播留给下一个 prompt）。
        entry.signal_cancel_if_armed();
    }

    // ============================================================
    // 挂载与回收（session/load · session/resume · session/close）
    // ============================================================

    /// 挂载会话。只有 load 请求历史快照，new / resume 仅订阅实时事件。
    /// 入表（幂等）→ 取 gate → arm 事件接收端 → subscribe。
    ///
    /// **arm 必须早于 subscribe**：网关的订阅会立刻推一份 `sync_session` 快照，arm 晚一步就没有
    /// 消费者，快照被丢弃（回放无从谈起）。两条动作封在一个方法里，顺序不会写错。
    ///
    /// 订阅失败 → 回滚（见下）并报错——不留一个「在表但收不到事件」的会话（那种会话的 prompt 会
    /// 静默挂起）。回滚的两个边界：
    ///
    /// - **只回收本次新建的条目**：重复挂载一个既有会话时，条目（含卡片记忆）与网关侧订阅本来
    ///   健康，一次失败的重复挂载不该把它们删掉；既有条目的订阅**不能**撤（那是它的健康订阅）；
    /// - **best-effort 撤销网关侧订阅**（只对新建条目）：`POST /api/session/subscribe` 是「先建
    ///   路由后应答」，响应丢失时网关仍认为本 client 订阅着该会话——
    ///   不撤销会把会话钉在网关内存里（release 被 409 拒绝、reaper 逐出不了）。
    ///
    /// 取 gate 会排队等同会话的在途轮次 / 上一次挂载收口（复用 `Turn` 的串行化语义）：挂载期间
    /// armed，同会话的 `session/prompt` 也排队等挂载结束——回放中途换掉事件通道会让回放读不到
    /// 快照帧。
    pub async fn attach_and_subscribe(
        &self,
        session_id: &str,
        replay: bool,
    ) -> Result<Attached, HubError> {
        let (mut attached, created) = self.attach_session(session_id).await?;
        let result = async {
            if replay {
                self.http
                    .subscribe(session_id, &self.client_id)
                    .await
                    .map_err(gateway_error)?;
                let snapshot = attached.read_snapshot(SNAPSHOT_TIMEOUT).await?;
                let mut images = Vec::new();
                let mut cards = ToolCards::default();
                attached.history =
                    super::translate::replay::project(&mut cards, &snapshot, &mut images);
                attached.rebuilt = Some(cards);
                let mut previews = Previews::new(&self.http, session_id);
                for (index, media) in images {
                    previews.append(&mut attached.history[index], &media).await;
                }
            } else if created {
                self.http
                    .subscribe_live(session_id, &self.client_id)
                    .await
                    .map_err(gateway_error)?;
            }
            Ok(())
        }
        .await;
        if let Err(error) = result {
            if created {
                self.rollback_subscription(session_id).await;
            } else if let Some(cx) = self.client_connection() {
                attached
                    .start_live(&cx, || Ok(()))
                    .map_err(|err| HubError::Gateway(err.to_string()))?;
            }
            return Err(error);
        }
        Ok(attached)
    }

    /// 挂载的第一段：入表 + gate + arm（见 [`SessionHub::attach_and_subscribe`]）。
    ///
    /// 返回 `(attached, created)`：`created` = 条目是否是**本次新建**的（回滚判据）
    /// ——第二道死流复查命中时也据此回滚。
    async fn attach_session(&self, session_id: &str) -> Result<(Attached, bool), HubError> {
        // 事件流已死 = 递不出任何事件（快照也不会来）：不挂一个注定失败的会话。
        if self.stream_dead.load(Ordering::SeqCst) {
            return Err(HubError::Disconnected);
        }
        let (entry, created) = self.entry_or_register(session_id);
        let gate = Arc::clone(&entry.gate).lock_owned().await;
        // 拿到 gate 之后再查一次（与 `begin_turn` 同款）：排队期间会话可能被 close 回收/决定回收（拒绝：
        // 挂载正在关闭的条目会以「快照超时」收场，且回滚判据 `created == false` 会跳过 unsubscribe，把会话
        // 钉在网关内存里）。新建条目不可能被拒，故这里不需要回滚。
        if !self.is_current_entry(session_id, &entry) {
            return Err(HubError::UnknownSession(session_id.to_string()));
        }
        // 再查一次事件流（与 `begin_turn` 同款）：排队期间泵可能已经退出。
        if self.stream_dead.load(Ordering::SeqCst) {
            // 本次新建的条目连同卡片记忆一起回滚：死流上不留「在表但无人投递」的半截会话；只回收新建条目
            // （既有条目是别的挂载/轮次正在用的，判据同 [`SessionHub::attach_and_subscribe`]）。
            // 本路径还没 subscribe，无需撤销网关侧订阅。
            if created {
                self.remove_entry(session_id);
            }
            return Err(HubError::Disconnected);
        }
        let Some(rx) = entry.arm_attached() else {
            // `close` 已决定回收（新建条目不可能：`closing` 只有并发 `close_session` 能置，
            // 而它必然 `remove_entry`）。
            return Err(HubError::UnknownSession(session_id.to_string()));
        };
        let previous = entry
            .inner
            .lock()
            .expect("entry mutex poisoned")
            .activation
            .take();
        // Drain a write that already passed its final identity check, without blocking prompts during normal edits.
        if let Some(token) = &previous {
            drop(token.lock().await);
        }
        Ok((
            Attached {
                previous,
                session_id: session_id.to_string(),
                entry,
                created,
                prefix: Vec::new(),
                history: Vec::new(),
                rebuilt: None,
                rx,
                mcp_attach: None,
                _gate: gate,
            },
            created,
        ))
    }

    async fn rollback_subscription(&self, session_id: &str) {
        if let Err(err) = self.http.unsubscribe(session_id, &self.client_id).await {
            tracing::warn!(session_id, error = %err, "acp: rollback unsubscribe failed");
        }
        self.remove_entry(session_id);
    }

    /// 同会话的 gate 持有到退订完成。超时不撤订，退订结果不确定时重新确认路由。
    pub async fn close_session(&self, session_id: &str) -> Result<(), HubError> {
        let Ok(entry) = self.entry(session_id) else {
            return Ok(());
        };
        if !entry.mark_closing() {
            return Err(HubError::Gateway(
                "session close already in progress".into(),
            ));
        }
        entry.signal_cancel_if_armed();
        let Ok(_gate) = tokio::time::timeout(CLOSE_GRACE, entry.gate.lock()).await else {
            entry.inner.lock().expect("entry mutex poisoned").closing = false;
            return Err(HubError::Timeout(format!(
                "session {session_id} still busy; retry close"
            )));
        };
        if !self.is_current_entry(session_id, &entry) {
            return Ok(());
        }
        if let Ok(active) = self.activation(session_id) {
            drop(active.token.lock().await);
        }
        // Keep the activation intact until we know the live subscription cannot be restored.
        if let Err(err) = self.http.unsubscribe(session_id, &self.client_id).await {
            if let Err(restore) = self.http.subscribe_live(session_id, &self.client_id).await {
                self.mcp.release_session(session_id);
                self.remove_entry(session_id);
                return Err(HubError::Gateway(format!(
                    "unsubscribe failed: {err}; could not restore subscription: {restore}; reload session"
                )));
            }
            entry.inner.lock().expect("entry mutex poisoned").closing = false;
            return Err(gateway_error(err));
        }
        self.mcp.release_session(session_id);
        // 网关有其他订阅者时不能逐出，交给 reaper 即可。
        if let Err(err) = self.http.release_session(session_id).await {
            tracing::warn!(session_id, error = %err, "acp: release failed during close");
        }
        self.remove_entry(session_id);
        Ok(())
    }

    pub(super) async fn shutdown_mcp(&self) {
        let sessions: Vec<_> = self
            .state
            .lock()
            .unwrap()
            .sessions
            .values()
            .cloned()
            .collect();
        for session in &sessions {
            session.mark_closing();
            session.disarm();
        }
        self.mcp.shutdown().await;
    }

    /// 取既有条目；不存在则建一个并入表（挂载路径用，幂等——重复挂载不丢卡片记忆）。
    ///
    /// 返回 `(entry, created)`：`created == true` 只对**本次新建**的条目——回滚时据此
    /// 决定要不要回收（既有条目不能误删）。
    fn entry_or_register(&self, session_id: &str) -> (Arc<SessionEntry>, bool) {
        let mut state = self.state.lock().expect("hub mutex poisoned");
        if let Some(entry) = state.sessions.get(session_id) {
            return (Arc::clone(entry), false);
        }
        let entry = Arc::new(SessionEntry::new(session_id));
        state
            .sessions
            .insert(session_id.to_string(), Arc::clone(&entry));
        (entry, true)
    }

    /// 条目是否**仍是表里的那一个**（`close` 后又 `load` 会建新条目——旧条目不认）。
    ///
    /// 与 arm 侧的两道防线合起来构成「close 与排队者两种排序都封死」（调用点
    /// `begin_turn` / `attach_session`，都在**拿到 gate 之后**复查）：
    ///
    /// - `close` 先连回收一起做完：条目已不在表内（`entry()` 失败或 `ptr_eq` 不成立）；
    /// - 排队者先拿到 gate（tokio Mutex 是 FIFO，先到者先得）：`close` 在**有界等待之前**
    ///   就落 `closing` 标记（[`SessionEntry::mark_closing`]），arm 在同一把锁上看到即拒绝
    ///   （[`SessionEntry::arm_turn`] / [`SessionEntry::arm_attached`]）——否则强迫回收会抽
    ///   掉它的通道，prompt / 挂载以误导性的「事件流终止」收场（消息已投递、后端照常起轮）。
    ///
    /// 拒绝语义 = `UnknownSession`：消息不投递，客户端拿到明确诊断。
    fn is_current_entry(&self, session_id: &str, entry: &Arc<SessionEntry>) -> bool {
        self.state
            .lock()
            .expect("hub mutex poisoned")
            .sessions
            .get(session_id)
            .is_some_and(|current| Arc::ptr_eq(current, entry))
    }

    /// 会话出表 + 卸下事件通道（卡片记忆随条目 `Arc` 释放）。
    ///
    /// 返回被移除的条目（不存在 → `None`）；重复调用幂等。
    fn remove_entry(&self, session_id: &str) -> Option<Arc<SessionEntry>> {
        let entry = self
            .state
            .lock()
            .expect("hub mutex poisoned")
            .sessions
            .remove(session_id);
        if let Some(entry) = &entry {
            entry.mark_closing();
            entry.disarm();
        }
        entry
    }

    /// 事件分流（WS 泵调用）：按 `meta.session_id` 投递到对应会话。
    ///
    /// 模型变更经 `claim_model_relay` 合并，其余交给会话条目按 WS 顺序投影。
    fn receive(self: &Arc<Self>, ws: &GatewayClient, event: WingEvent) {
        match event {
            WingEvent::ToolCallRequest {
                call_id,
                name,
                arguments,
            } => {
                if self.client_connection().is_some() {
                    self.mcp.dispatch(
                        ws.request_sender(),
                        WsToolCallRequest {
                            frame_type: "tool_call_request".into(),
                            call_id,
                            name,
                            arguments,
                        },
                    );
                }
            }
            WingEvent::ToolCallCancel { call_id } => self.mcp.cancel(&call_id),
            event => self.dispatch(event),
        }
    }

    fn dispatch(self: &Arc<Self>, event: WingEvent) {
        if let WingEvent::Error {
            message,
            error_code,
            meta,
            ..
        } = &event
            && error_code.as_deref() == Some(FEEDBACK_WAITER_INACTIVE)
        {
            tracing::warn!(
                session_id = ?meta.session_id,
                request_id = %meta.request_id,
                reason = %message,
                "acp: ask answer rejected"
            );
            return;
        }
        let Some(session_id) = event.session_id().map(str::to_string) else {
            // 全局事件（无 session_id）：ACP 侧没有对应物。
            tracing::debug!(event_type = event.event_type(), "acp: global event dropped");
            return;
        };
        let entry = self
            .entry(&session_id)
            .inspect_err(|_| {
                tracing::debug!(
                    session_id,
                    event_type = event.event_type(),
                    "acp: event for an unknown session dropped"
                );
            })
            .ok();
        if let Some(entry) = entry {
            if super::model::is_model_change(&event) && entry.claim_model_relay() {
                let hub = Arc::clone(self);
                let relay = Arc::clone(&entry);
                tokio::spawn(async move {
                    relay.relay_model_change(&hub).await;
                });
            }
            entry.dispatch(self, event);
        }
    }

    /// WS 事件流结束的第一步：让所有在途 prompt 的接收端立刻结束
    /// （它们随即以 JSON-RPC error 收口，见 `agent::run_turn`）。
    fn fail_in_flight(&self) {
        let sessions: Vec<Arc<SessionEntry>> = self
            .state
            .lock()
            .expect("hub mutex poisoned")
            .sessions
            .values()
            .cloned()
            .collect();
        for entry in sessions {
            entry.cancel_setup.notify_waiters();
            entry.disarm();
        }
    }

    /// 等在途 prompt 的响应入队（有界）；返回是否已收干净。
    async fn drain_pending_replies(&self, timeout: Duration) -> bool {
        self.pending.wait_idle(timeout).await
    }

    /// 客户端关连接（`agent::serve` 的 watcher 任务调用；幂等）。
    pub fn note_client_closed(&self) {
        self.client_closed.note();
    }

    /// 等客户端关连接，或等到窗口耗尽（收尾用，见 [`DRAIN_GRACE`]）。
    async fn wait_client_closed(&self, timeout: Duration) {
        self.client_closed.wait(timeout).await;
    }

    /// 取得在途响应凭据（prompt handler 用；应答之后释放，见 [`PendingReply`]）。
    pub fn pending_reply(&self) -> PendingReply {
        PendingReply {
            _guard: self.pending.acquire(),
        }
    }

    /// WS 事件流结束的最后一步：广播 closed（前台 future 据此退出进程）。
    fn mark_closed(&self) {
        // `send_replace`：即使没有等待者也要把状态留在 watch 里（`closed()` 先查状态）。
        self.closed.send_replace(true);
    }

    /// WS 事件流终止（`SessionHub::start` 之后随时可能触发）。
    pub async fn closed(&self) {
        let mut rx = self.closed_rx.clone();
        if *rx.borrow() {
            return;
        }
        let _ = rx.wait_for(|closed| *closed).await;
    }

    /// 置「事件流已死」并唤醒等待者（泵进入收尾的第一步）。
    fn mark_stream_dead(&self) {
        self.stream_dead.store(true, Ordering::SeqCst);
        self.stream_dead_notify.notify_waiters();
    }

    /// 等「事件流已死」（粘性；已死则立刻返回）。
    ///
    /// 在途 ask 等待客户端作答时用它做 `select!` 的另一臂（见 `agent::run_turn`）：
    /// WS 一断就（用默认答案）收口，让轮次走到既有的「gateway event stream ended」错误
    /// 分支——否则 `session/prompt` 会一直卡在客户端请求上，只以连接消失告终。
    pub async fn stream_dead(&self) {
        loop {
            // 先登记再复查：漏掉「登记与检查之间刚置位」的窗口。
            let notified = self.stream_dead_notify.notified();
            if self.stream_dead.load(Ordering::SeqCst) {
                return;
            }
            notified.await;
        }
    }
}

// ============================================================
// WS 事件泵
// ============================================================

/// WS 收事件 + 出站命令的唯一执行者（见模块文档：连接不可 Clone）。
async fn pump(
    mut ws: GatewayClient,
    hub: Weak<SessionHub>,
    mut outbound: mpsc::Receiver<ClientRequest>,
) {
    loop {
        tokio::select! {
            event = ws.recv_event() => {
                match event {
                    Some(event) => match hub.upgrade() {
                        Some(hub) => {
                            hub.receive(&ws, event);
                            if hub.stream_dead.load(Ordering::SeqCst) { break; }
                        }
                        // hub 已释放（进程正在收尾）：停止消费。
                        None => break,
                    },
                    None => {
                        tracing::warn!("acp: gateway event stream ended");
                        break;
                    }
                }
            }
            command = outbound.recv() => {
                match command {
                    Some(request) => {
                        if let Err(err) = ws.request_sender().send_confirmed(request).await {
                            tracing::warn!(error = ?err, "acp: send_message failed");
                            break;
                        }
                    }
                    // hub 被丢弃 = 进程收尾。
                    None => break,
                }
            }
        }
    }
    if let Some(hub) = hub.upgrade() {
        // 收尾四步，顺序是语义的一部分（见 DRAIN_GRACE 与 stream_dead）：0. 置「事件流已死」（粘性，
        // 新 turn 立刻失败、在途 ask 醒来）；1. 让在途 prompt 立刻失败（接收端关闭）；2. 等它们把
        // JSON-RPC error 交给出站队列（有界）；3. 等客户端关连接（有界），再广播 closed 退出。
        hub.mcp.stop();
        hub.mark_stream_dead();
        hub.fail_in_flight();
        if !hub.drain_pending_replies(DRAIN_GRACE).await {
            tracing::warn!(
                timeout_s = DRAIN_GRACE.as_secs(),
                "acp: in-flight prompts did not drain in time; exiting anyway"
            );
        }
        // 让错误帧真的写到客户端再退：SDK 的「有限前台」收尾不等物理写出
        // （见 DRAIN_GRACE 的说明），等客户端关连接（或最坏再等 DRAIN_GRACE）。
        hub.wait_client_closed(DRAIN_GRACE).await;
        hub.mark_closed();
    }
}

// ============================================================
// 一轮 prompt
// ============================================================

/// `session/new` 的入参（进程级默认值 + 客户端给的 cwd）。
#[derive(Debug, Clone)]
pub struct NewSessionParams {
    /// 工作目录（会话 workspace；必须绝对路径且存在）。
    pub workspace: PathBuf,
    pub defaults: super::AcpArgs,
}

// ============================================================
// 挂载句柄（session/load · session/resume）
// ============================================================

fn inactive() -> Error {
    Error::new(
        -32602,
        "Session is not active on this connection. Open it first.",
    )
}

pub(super) struct Activation {
    entry: Arc<SessionEntry>,
    token: Arc<tokio::sync::Mutex<()>>,
}

impl Activation {
    fn current(&self, state: &EntryState) -> bool {
        !state.closing
            && state
                .activation
                .as_ref()
                .is_some_and(|token| Arc::ptr_eq(token, &self.token))
    }

    pub(super) async fn begin_write(&self) -> Result<tokio::sync::MutexGuard<'_, ()>, Error> {
        let guard = self.token.lock().await;
        if !self.current(&self.entry.inner.lock().expect("entry mutex poisoned")) {
            return Err(inactive());
        }
        Ok(guard)
    }

    pub(super) fn update(&self, peer: &Peer, update: SessionUpdate) -> Result<(), Error> {
        let state = self.entry.inner.lock().expect("entry mutex poisoned");
        if self.current(&state) {
            peer.update(&SessionId::new(self.entry.id.clone()), update)?;
        }
        Ok(())
    }
}

/// 挂载期间暂存实时事件。回放后在同一把锁内排空缓存、切换为直接推送。
pub struct Attached {
    previous: Option<Arc<tokio::sync::Mutex<()>>>,
    created: bool,
    prefix: Vec<WingEvent>,
    history: Vec<SessionUpdate>,
    rebuilt: Option<ToolCards>,
    session_id: String,
    entry: Arc<SessionEntry>,
    rx: mpsc::Receiver<WingEvent>,
    mcp_attach: Option<mcp::AttachOutcome>,
    /// 持有到挂载结束：挂载期间同会话的 prompt 在 `begin_turn` 里排队等它。
    _gate: OwnedMutexGuard<()>,
}

impl Attached {
    /// Publish the successful activation and release the prompt gate before optional lookups.
    pub(super) fn activate(mut self) -> Activation {
        let token = Arc::new(tokio::sync::Mutex::new(()));
        self.previous = None;
        self.entry
            .inner
            .lock()
            .expect("entry mutex poisoned")
            .activation = Some(Arc::clone(&token));
        Activation {
            entry: Arc::clone(&self.entry),
            token,
        }
    }

    pub(super) async fn prepare_mcp(
        &mut self,
        hub: &SessionHub,
        peer: &Peer,
        servers: Vec<mcp::Server>,
    ) -> Result<(), Error> {
        let cancel = Arc::clone(&self.entry);
        let closing = cancel.cancel_setup.notified();
        let result = if self.entry.is_closing() {
            Err("Session closing")
        } else {
            tokio::select! {
                biased;
                () = closing => Err("Session closing"),
                () = hub.stream_dead() => Err("MCP gateway disconnected"),
                result = mcp::Activation::attach(
                    &cancel.mcp,
                    &hub.mcp,
                    peer,
                    &self.session_id,
                    servers,
                ) => result,
            }
        };
        let outcome = match result {
            Ok(outcome) => outcome,
            Err(detail) => {
                cancel.mcp.lock().await.mark_failed();
                if self.created {
                    hub.rollback_subscription(&self.session_id).await;
                } else {
                    self.start_live(peer, || Ok(()))?;
                }
                return Err(Error::new(-32603, detail));
            }
        };
        let refs = hub.mcp.tool_refs_for_keys(&outcome.keys);
        if let Err(detail) = hub.sync_session_mcp_refs(&cancel, refs).await {
            let timeout_error = hub
                .mcp
                .rollback_session_attach(&self.session_id, &outcome)
                .await;
            cancel.mcp.lock().await.mark_failed();
            if self.created {
                hub.rollback_subscription(&self.session_id).await;
            } else {
                self.start_live(peer, || Ok(()))?;
            }
            return Err(Error::new(-32603, timeout_error.unwrap_or(detail)));
        }
        self.mcp_attach = Some(outcome);
        Ok(())
    }

    /// 在同一把锁内确认缓存完整、排入 new 响应或回放，并切换到直接推送。
    pub(super) fn start_live(
        &mut self,
        cx: &Peer,
        ready: impl FnOnce() -> Result<(), Error>,
    ) -> Result<(), Error> {
        let mut state = self.entry.inner.lock().expect("entry mutex poisoned");
        if self.rx.is_closed() {
            return Err(Error::internal_error()
                .data("session attach buffer full or stream closed; reload session"));
        }
        ready()?;
        let session_id = SessionId::new(self.session_id.as_str());
        for update in self.history.drain(..) {
            send_update(cx, &session_id, update)?;
        }
        let previous = self
            .rebuilt
            .take()
            .map(|cards| std::mem::replace(&mut state.tools, cards));
        for event in self
            .prefix
            .drain(..)
            .chain(std::iter::from_fn(|| self.rx.try_recv().ok()))
        {
            if let Err(error) = state.publish(cx, &self.session_id, &event) {
                if let Some(cards) = previous {
                    state.tools = cards;
                }
                return Err(error);
            }
        }
        state.attach_armed = false;
        Ok(())
    }

    pub async fn rollback(&mut self, hub: &SessionHub) {
        if let Some(outcome) = self.mcp_attach.take() {
            let _ = hub
                .mcp
                .rollback_session_attach(&self.session_id, &outcome)
                .await;
        }
        self.entry.mcp.lock().await.mark_failed();
        if self.created {
            hub.rollback_subscription(&self.session_id).await;
        }
    }

    /// 本会话的 wing 会话 id（原样作 ACP sessionId）。
    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    /// 读事件直到 `sync_session` 快照（有界超时）。
    ///
    /// 订阅快照带 agent，回退历史的广播不带。只有拿到订阅快照后才能丢掉此前的帧，
    /// 重挂失败时原订阅还需要它们。
    /// 错误：窗口耗尽 → [`HubError::Timeout`]；事件流终止（WS 断开 / hub 收尾）
    /// → [`HubError::Disconnected`]（快照不会来了，别让客户端干等）。
    pub async fn read_snapshot(&mut self, timeout: Duration) -> Result<WingEvent, HubError> {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            match tokio::time::timeout_at(deadline, self.rx.recv()).await {
                Ok(Some(event)) => {
                    if matches!(&event, WingEvent::SyncSession(snapshot) if snapshot.agent.is_some())
                    {
                        self.prefix.clear();
                        return Ok(event);
                    }
                    self.prefix.push(event);
                    if self.prefix.len() >= EVENT_BUFFER {
                        return Err(HubError::Gateway(
                            "too many events before subscription snapshot".into(),
                        ));
                    }
                }
                Ok(None) => return Err(HubError::Disconnected),
                Err(_) => {
                    return Err(HubError::Timeout(format!(
                        "session {}: sync_session snapshot did not arrive within {} ms",
                        self.session_id,
                        timeout.as_millis(),
                    )));
                }
            }
        }
    }

    /// 快照 → 回放 update 序列（同时写进本会话的卡片记忆，见
    /// [`SessionEntry::replay_updates`]）。
    pub fn replay_updates(&self, snapshot: &WingEvent) -> Vec<SessionUpdate> {
        self.entry.replay_updates(snapshot)
    }
}

impl Drop for Attached {
    fn drop(&mut self) {
        if let Some(previous) = self.previous.take() {
            self.entry
                .inner
                .lock()
                .expect("entry mutex poisoned")
                .activation = Some(previous);
        }
        self.entry.disarm();
    }
}

// ============================================================
// 在途响应凭据
// ============================================================

/// 在途 prompt 响应的计数器：WS 断开的收尾窗口等它归零，才广播 `closed` 退进程。
///
/// 计的是**响应凭据**而不是 turn：turn 在 `run_turn` 返回时就 drop 了，而响应还要
/// 多走一步（`responder.respond_with_error` 把帧送进出站队列）。凭据由 prompt
/// handler 在应答之后释放，于是「归零」= 每个在途 prompt 的错误都已入队；收尾再
/// 等客户端关连接（见 [`DRAIN_GRACE`]）才会退出——SDK 的有限前台收尾不等物理写出，
/// 进程退得太早会把这些帧一起带走。
#[derive(Default)]
struct PendingReplies {
    count: AtomicUsize,
    idle: Notify,
}

impl PendingReplies {
    fn acquire(self: &Arc<Self>) -> PendingReplyGuard {
        self.count.fetch_add(1, Ordering::SeqCst);
        PendingReplyGuard(Arc::clone(self))
    }

    fn is_idle(&self) -> bool {
        self.count.load(Ordering::SeqCst) == 0
    }

    /// 等到没有在途响应（或有界超时）；返回是否已收干净。
    async fn wait_idle(&self, timeout: Duration) -> bool {
        tracing::debug!(
            pending = self.count.load(Ordering::SeqCst),
            "acp: waiting for in-flight prompt replies"
        );
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            // 先注册再复查：漏掉「注册与检查之间刚递减」的窗口。
            let notified = self.idle.notified();
            if self.is_idle() {
                return true;
            }
            if tokio::time::timeout_at(deadline, notified).await.is_err() {
                return self.is_idle();
            }
        }
    }
}

struct PendingReplyGuard(Arc<PendingReplies>);

impl Drop for PendingReplyGuard {
    fn drop(&mut self) {
        if self.0.count.fetch_sub(1, Ordering::SeqCst) == 1 {
            self.0.idle.notify_waiters();
        }
    }
}

/// 在途 prompt 的响应凭据（见 [`PendingReplies`]）：handler 取得，**应答之后**释放。
#[must_use]
pub struct PendingReply {
    _guard: PendingReplyGuard,
}

/// 客户端（ACP 连接）关连接的通知：收尾窗口据此尽早退出（见 [`DRAIN_GRACE`]）。
#[derive(Default)]
struct ClientClosed {
    closed: AtomicBool,
    notify: Notify,
}

impl ClientClosed {
    fn note(&self) {
        self.closed.store(true, Ordering::SeqCst);
        self.notify.notify_waiters();
    }

    fn is_closed(&self) -> bool {
        self.closed.load(Ordering::SeqCst)
    }

    async fn wait(&self, timeout: Duration) {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let notified = self.notify.notified();
            if self.is_closed() {
                return;
            }
            if tokio::time::timeout_at(deadline, notified).await.is_err() {
                return;
            }
        }
    }
}

/// 一轮在途 prompt：事件接收端 + gate guard + 会话级工具卡片状态。
///
/// Drop = 收口（卸下事件通道、释放 gate，让排队的下一个 prompt 继续；在途计数递减）。
pub struct Turn {
    session_id: String,
    entry: Arc<SessionEntry>,
    outbound: mpsc::Sender<ClientRequest>,
    rx: mpsc::Receiver<WingEvent>,
    /// 本轮的「已请求取消」信号（见 [`SessionEntry::cancel`]）。
    cancelled: watch::Receiver<bool>,
    origin: String,
    awaiting_ack: bool,
    interrupt_sent: bool,
    deferred: VecDeque<WingEvent>,
    /// 持有到轮次结束：同会话第二个 prompt 在 `begin_turn` 里排队等它。
    _gate: OwnedMutexGuard<()>,
}

impl Turn {
    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    /// Returns false if cancelled before enqueue. A refresh has no gateway turn to interrupt yet.
    pub(super) async fn submit(&self, hub: &SessionHub, content: String) -> Result<bool, HubError> {
        let cancelled = self.entry.cancel_setup.notified();
        let check_stream = || {
            if hub.stream_dead.load(Ordering::SeqCst) {
                return Err(HubError::Disconnected);
            }
            Ok(())
        };
        if self
            .entry
            .inner
            .lock()
            .unwrap()
            .prompt
            .as_ref()
            .is_none_or(|p| p.cancel_pending)
        {
            check_stream()?;
            return Ok(false);
        }
        let request = ClientRequest {
            request_id: self.origin.clone(),
            session_id: self.session_id.clone(),
            content,
            tool_call_id: None,
            media: None,
            origin_session_id: None,
        };
        let prepare = async {
            let refs = {
                let mut activation = self.entry.mcp.lock().await;
                activation.prepare(&hub.mcp).await.map_err(HubError::Mcp)?
            };
            hub.sync_session_mcp_refs(&self.entry, refs)
                .await
                .map_err(HubError::Mcp)?;
            let permit = self
                .outbound
                .reserve()
                .await
                .map_err(|_| HubError::Disconnected)?;
            Ok::<_, HubError>(permit)
        };
        let permit = tokio::select! {
            biased;
            () = hub.stream_dead() => return Err(HubError::Disconnected),
            () = cancelled => {
                // fail_in_flight also wakes cancel_setup, after setting the sticky flag.
                check_stream()?;
                return Ok(false);
            },
            ready = prepare => ready?,
        };
        let state = self.entry.inner.lock().unwrap();
        check_stream()?;
        if state.prompt.as_ref().is_none_or(|p| p.cancel_pending) {
            return Ok(false);
        }
        permit.send(request);
        Ok(true)
    }

    pub(super) fn acknowledged(&mut self) {
        self.awaiting_ack = false;
        let ack = {
            let mut state = self.entry.inner.lock().expect("entry mutex poisoned");
            state.prompt.as_mut().and_then(|prompt| prompt.ack.take())
        };
        if let Some(ack) = ack {
            let _ = ack.send(true);
        }
    }

    pub(super) fn pending_command(&self, id: &str) -> Option<String> {
        let state = self.entry.inner.lock().expect("entry mutex poisoned");
        state.prompt.as_ref()?.commands.get(id)?.clone()
    }

    pub(super) fn answer_failed(&self, event: &WingEvent) -> bool {
        let WingEvent::Error { meta, .. } = event else {
            return false;
        };
        self.entry
            .inner
            .lock()
            .expect("entry mutex poisoned")
            .prompt
            .as_ref()
            .is_some_and(|p| p.answers.contains_key(&meta.request_id))
    }

    pub(super) async fn abort_feedback(&self, hub: &SessionHub) -> Error {
        if self.entry.has_turn_in_flight()
            && hub.http.interrupt_session(&self.session_id).await.is_err()
        {
            return Error::new(
                -32603,
                "Could not deliver the answer or interrupt the turn. Check the session in Wing.",
            );
        }
        Error::new(
            -32603,
            "Could not route the answer. Check the session in Wing.",
        )
    }

    /// interrupt 只在持有本轮 gate 的任务内发送。已收到终态时不再对后续轮次发请求。
    pub async fn next_event(&mut self, hub: &SessionHub) -> Result<WingEvent, HubError> {
        loop {
            let event = if let Some(event) = self.deferred.pop_front() {
                event
            } else {
                tokio::select! {
                    biased;
                    event = self.rx.recv() => event.ok_or(HubError::Disconnected)?,
                    // Dispatch can wake cancellation just before queuing the commit. ACK before interrupt can fail.
                    _ = async { let _ = self.cancelled.wait_for(|cancelled| *cancelled).await; }, if !self.interrupt_sent && !self.awaiting_ack => {
                        self.interrupt_sent = true;
                        if self.entry.has_turn_in_flight() {
                            hub.http.interrupt_session(&self.session_id).await.map_err(|err| {
                                HubError::Gateway(format!("interrupt failed; session may still be running: {err}"))
                            })?;
                        }
                        continue;
                    }
                }
            };
            match &event {
                WingEvent::ToolCallResult {
                    tool_call_id,
                    tool_media,
                    ..
                } => {
                    let update = self
                        .entry
                        .inner
                        .lock()
                        .expect("entry mutex poisoned")
                        .tools
                        .media_update(tool_call_id);
                    if let (Some(mut update), Some(peer)) = (update, hub.client_connection()) {
                        let mut previews = Previews::new(&hub.http, &self.session_id);
                        tokio::select! {
                            _ = self.cancelled.wait_for(|cancelled| *cancelled) => {},
                            () = hub.stream_dead() => {},
                            () = previews.append(&mut update, tool_media) => {
                                send_update(&peer, &SessionId::new(self.session_id.clone()), update).map_err(|_| HubError::Disconnected)?;
                            }
                        }
                    }
                    continue;
                }
                WingEvent::Interrupted {
                    dropped_request_ids,
                    ..
                } => {
                    if !self.interrupt_sent
                        && !dropped_request_ids.contains(&self.origin)
                        && self.still_running(hub).await?
                    {
                        continue;
                    }
                }
                WingEvent::SessionHistoryRefreshed(_) => {
                    return Err(HubError::Gateway(
                        "input left the queue without a confirmed commit; check session history"
                            .into(),
                    ));
                }
                _ => {}
            }
            return Ok(event);
        }
    }

    /// 外端 interrupt 可能晚于新 worker 的提交。通过同一 WS 的有序快照确认，避免 HTTP 状态抢在终态之前。
    async fn still_running(&mut self, hub: &SessionHub) -> Result<bool, HubError> {
        if !self.entry.has_turn_in_flight() {
            return Ok(true);
        }
        hub.http
            .subscribe(&self.session_id, &hub.client_id)
            .await
            .map_err(gateway_error)?;
        tokio::time::timeout(SNAPSHOT_TIMEOUT, async {
            while self.deferred.len() < EVENT_BUFFER {
                let event = self.rx.recv().await.ok_or(HubError::Disconnected)?;
                match event {
                    WingEvent::SyncSession(snapshot) if snapshot.agent.is_some() => {
                        return Ok(snapshot.status.turn_in_flight());
                    }
                    WingEvent::TurnStarted { .. } => return Ok(false),
                    WingEvent::TurnResult { .. } | WingEvent::Error { .. } => {
                        self.deferred.push_front(event);
                        return Ok(true);
                    }
                    other => self.deferred.push_back(other),
                }
            }
            Err(HubError::Gateway("too many pending prompt events".into()))
        })
        .await
        .map_err(|_| HubError::Timeout("missing session snapshot after interrupt".into()))?
    }

    /// 外端可以先回答权限请求。同轮其他 Ask 保持 FIFO，已经结算的请求不再回写。
    pub async fn ask_ended(&mut self, id: &str) -> Result<bool, HubError> {
        loop {
            let event = tokio::select! {
                _ = self.cancelled.wait_for(|cancelled| *cancelled) => return Ok(false),
                event = self.rx.recv() => event.ok_or(HubError::Disconnected)?,
            };
            match event {
                WingEvent::AskSettled {
                    tool_call_id,
                    state,
                    ..
                } if tool_call_id == id => {
                    return Ok(!matches!(state, crate::protocol::AskEndState::Interrupted));
                }
                WingEvent::AskSettled { tool_call_id, .. } => {
                    self.deferred.retain(|e| {
                        !matches!(e, WingEvent::Ask { tool_call_id: pending, .. } if pending == &tool_call_id)
                    });
                }
                // 真正打断工具的网关会先结算 Ask。迟到的会话中断不能关掉新权限卡。
                WingEvent::Ask { .. }
                | WingEvent::AssistantTurn { .. }
                | WingEvent::Interrupted { .. }
                | WingEvent::ToolCallResult { .. } => {
                    if self.deferred.len() >= EVENT_BUFFER {
                        return Err(HubError::Gateway("too many pending prompt events".into()));
                    }
                    self.deferred.push_back(event);
                }
                WingEvent::TurnStarted { .. }
                | WingEvent::SessionHistoryRefreshed(_)
                | WingEvent::TurnResult { .. }
                | WingEvent::Error { .. } => {
                    self.deferred.push_front(event);
                    return Ok(false);
                }
                _ => continue,
            }
        }
    }

    /// 应答一个 Ask（经 WS 出站队列，定向 resolve feedback waiter）。
    ///
    /// 答案格式：`header: answer` 逐行 / 多选逗号 / 未答占位 / 取消哨兵
    /// （契约见 `shared::panels::ask`；三径分流见 `ask.rs`）。
    pub async fn answer_ask(&self, tool_call_id: &str, content: &str) -> Result<(), HubError> {
        let request_id = crate::protocol::generate_request_id();
        {
            let mut state = self.entry.inner.lock().expect("entry mutex poisoned");
            let Some(prompt) = &mut state.prompt else {
                return Ok(());
            };
            if prompt.cancel_pending {
                return Ok(());
            }
            prompt
                .answers
                .insert(request_id.clone(), tool_call_id.to_owned());
        }
        self.outbound
            .send(ClientRequest {
                request_id,
                session_id: self.session_id.clone(),
                content: content.to_string(),
                tool_call_id: Some(tool_call_id.to_string()),
                media: None,
                origin_session_id: None,
            })
            .await
            .map_err(|_| HubError::Disconnected)
    }
}

impl Drop for Turn {
    fn drop(&mut self) {
        self.entry.disarm();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::SessionSnapshot;
    use agent_client_protocol::schema::v1::ElicitationCapabilities;
    use agent_client_protocol::schema::v1::ElicitationFormCapabilities;
    use serde_json::json;

    /// [`await_until`] 让出执行权的次数上限。被等的任务都在同一进程里推进到它的下一个
    /// await 点，几次就够；给足 10000 次是为了「挂住」不会伪装成「条件不成立」之外的失败。
    const AWAIT_UNTIL_YIELDS: usize = 10_000;

    fn event(session_id: &str) -> WingEvent {
        serde_json::from_value(json!({
            "type": "text",
            "content": "hi",
            "created_at": "2026-01-01T00:00:00+00:00",
            "session_id": session_id,
            "request_id": "req-1",
        }))
        .expect("fixture decodes")
    }

    fn control(kind: &str, request: &str) -> WingEvent {
        serde_json::from_value(json!({
            "type": kind, "session_id": "s1", "request_id": request, "created_at": "c",
            "message": "boom", "dropped_request_ids": [], "content": "local",
            "message_uuid": "msg", "origin_request_ids": [request],
        }))
        .unwrap()
    }

    #[tokio::test]
    async fn dropping_unacknowledged_v2_prompt_releases_its_ack_barrier() {
        let (hub, mut outbound) = test_hub();
        hub.register("s1");
        let turn = hub.begin_prompt("s1", Some(Vec::new())).await.unwrap();
        assert!(turn.submit(&hub, "local".into()).await.unwrap());
        let ClientRequest { request_id, .. } = outbound.recv().await.unwrap();
        hub.dispatch(control("user_message_committed", &request_id));
        drop(turn);
    }

    #[tokio::test]
    async fn mcp_ref_sync_reports_update_failure_and_applies_removed_refs() {
        let (hub, _outbound, lines) = recording_http_failure("/api/session/update").await;
        let entry = hub.register("s1");
        let error = hub
            .sync_session_mcp_refs(&entry, vec!["host.b".into(), "host.a".into()])
            .await
            .expect_err("failed update must be visible");
        assert!(
            error.contains("Could not update the session tool selection"),
            "{error}"
        );
        assert!(entry.mcp_refs.lock().unwrap().is_empty());
        hub.sync_session_mcp_refs(&entry, vec!["host.b".into(), "host.a".into()])
            .await
            .expect("retry succeeds");
        assert_eq!(*entry.mcp_refs.lock().unwrap(), vec!["host.a", "host.b"]);
        hub.sync_session_mcp_refs(&entry, vec!["host.b".into()])
            .await
            .expect("removal succeeds");
        assert_eq!(*entry.mcp_refs.lock().unwrap(), vec!["host.b"]);
        let lines = lines.lock().unwrap();
        assert_eq!(lines.len(), 3);
        assert!(
            lines
                .iter()
                .all(|line| line.contains("/api/session/update"))
        );
    }

    #[tokio::test]
    async fn v2_commit_must_reach_the_responder_before_an_interrupt_can_fail() {
        let (hub, mut outbound) = hub_with_dead_http().await;
        let entry = hub.register("s1");
        let mut turn = hub.begin_prompt("s1", Some(Vec::new())).await.unwrap();
        assert!(turn.submit(&hub, "local".into()).await.unwrap());
        let ClientRequest { request_id, .. } = outbound.recv().await.unwrap();
        hub.request_cancel("s1");
        // Drive the same wakeup as dispatch, pausing before it enqueues the committed event.
        entry.cancel.send_replace(true);
        {
            let next = turn.next_event(&hub);
            tokio::pin!(next);
            assert!(futures_util::poll!(&mut next).is_pending());
            assert!(entry.deliver(control("user_message_committed", &request_id)));
            assert!(matches!(
                next.await,
                Ok(WingEvent::UserMessageCommitted { .. })
            ));
        }
        turn.acknowledged();
        assert!(
            turn.next_event(&hub)
                .await
                .unwrap_err()
                .to_string()
                .contains("interrupt failed")
        );
    }

    #[tokio::test]
    async fn cancellation_cannot_escape_a_finished_or_uncommitted_turn() {
        let (hub, mut outbound, lines) = hub_with_recording_http().await;
        hub.register("s1");
        for kind in ["user_message_committed", "user_messages_dropped"] {
            let mut turn = hub.begin_turn("s1", "local").await.unwrap();
            let ClientRequest { request_id, .. } = outbound.recv().await.unwrap();
            hub.dispatch(control(kind, &request_id));
            hub.request_cancel("s1");
            hub.dispatch(control("turn_result", &request_id));
            assert!(matches!(
                turn.next_event(&hub).await,
                Ok(WingEvent::TurnResult { .. })
            ));
            assert!(lines.lock().unwrap().is_empty());
        }
        let (hub, mut outbound) = hub_with_dead_http().await;
        hub.register("s1");
        let mut turn = hub.begin_turn("s1", "local").await.unwrap();
        let ClientRequest { request_id, .. } = outbound.recv().await.unwrap();
        hub.dispatch(control("user_message_committed", &request_id));
        hub.request_cancel("s1");
        let error = turn
            .next_event(&hub)
            .await
            .expect_err("interrupt transport failed");
        assert!(error.to_string().contains("session may still be running"));
    }

    #[tokio::test]
    async fn external_settlement_preserves_other_open_questions_and_terminal_order() {
        let (hub, mut outbound) = test_hub();
        hub.register("s1");
        let mut turn = hub.begin_turn("s1", "local").await.unwrap();
        let ClientRequest { request_id, .. } = outbound.recv().await.unwrap();
        hub.dispatch(control("user_message_committed", &request_id));
        for (kind, id) in [
            ("ask", "second"),
            ("ask", "third"),
            ("ask_settled", "second"),
            ("ask_settled", "first"),
        ] {
            hub.dispatch(
                serde_json::from_value(json!({
                    "type": kind, "session_id":"s1", "request_id":request_id, "created_at":"c",
                    "tool_call_id":id, "questions":[], "state":"answered", "answer":"yes",
                }))
                .unwrap(),
            );
        }
        turn.ask_ended("first").await.unwrap();
        assert!(
            matches!(turn.next_event(&hub).await, Ok(WingEvent::Ask { tool_call_id, .. }) if tool_call_id == "third")
        );
        turn.answer_ask("third", "yes").await.unwrap();
        let ClientRequest { tool_call_id, .. } = outbound.recv().await.unwrap();
        assert_eq!(tool_call_id.as_deref(), Some("third"));
        hub.dispatch(control("turn_started", "next"));
        turn.ask_ended("last").await.unwrap();
        assert!(matches!(
            turn.next_event(&hub).await,
            Ok(WingEvent::TurnStarted { .. })
        ));
    }

    #[tokio::test]
    async fn unconfirmed_batch_fails_only_after_input_disappears_from_the_queue() {
        let (hub, mut outbound) = test_hub();
        hub.register("s1");
        let mut turn = hub.begin_turn("s1", "local").await.unwrap();
        let ClientRequest { request_id, .. } = outbound.recv().await.unwrap();
        let WingEvent::SyncSession(mut snapshot) = sync_event("s1") else {
            unreachable!()
        };
        let message = crate::protocol::QueuedUserMessage {
            origin_request_id: request_id,
            content: "local".into(),
            media: vec![],
            sender: None,
            origin_session_id: None,
        };
        hub.dispatch(WingEvent::UserMessageQueued {
            message: message.clone(),
            meta: event("s1").meta().unwrap().clone(),
        });
        snapshot.pending_user_messages.push(message);
        hub.dispatch(WingEvent::SessionHistoryRefreshed(snapshot.clone()));
        hub.dispatch(control("turn_result", "external"));
        assert!(turn.rx.is_empty());
        snapshot.pending_user_messages.clear();
        hub.dispatch(WingEvent::SessionHistoryRefreshed(snapshot));
        assert!(matches!(
            turn.next_event(&hub).await,
            Err(HubError::Gateway(_))
        ));
    }

    #[tokio::test]
    async fn mount_overflow_leaves_other_sessions_running() {
        let (hub, mut outbound) = test_hub();
        hub.register("other");
        let mut turn = hub.begin_turn("other", "prompt").await.unwrap();
        let (mut attached, _) = hub.attach_session("s1").await.unwrap();
        for _ in 0..=EVENT_BUFFER {
            hub.dispatch(event("s1"));
        }
        assert!(!hub.stream_dead.load(Ordering::SeqCst));
        assert!(attached.rx.is_closed());
        let ClientRequest { request_id, .. } = outbound.recv().await.unwrap();
        let mut terminal = control("turn_result", &request_id);
        if let WingEvent::TurnResult { meta, .. } = &mut terminal {
            meta.session_id = Some("other".into());
        }
        hub.dispatch(terminal);
        assert!(matches!(
            turn.next_event(&hub).await,
            Ok(WingEvent::TurnResult { .. })
        ));
        assert!(attached.read_snapshot(SNAPSHOT_TIMEOUT).await.is_err());
    }

    #[test]
    fn late_errors_and_interrupts_cannot_settle_a_queued_prompt() {
        let (hub, _rx) = test_hub();
        let entry = hub.register("s1");
        let mut first = entry.arm_turn("old".into()).unwrap();
        hub.dispatch(control("turn_result", "old"));
        assert!(matches!(first.try_recv(), Ok(WingEvent::TurnResult { .. })));
        entry.disarm();
        let mut next = entry.arm_turn("next".into()).unwrap();
        for kind in ["error", "done", "interrupted", "turn_result"] {
            hub.dispatch(control(kind, "old"));
        }
        assert!(next.is_empty());
        hub.dispatch(control("error", "next"));
        assert!(matches!(next.try_recv(), Ok(WingEvent::Error { .. })));
    }

    #[test]
    fn interrupted_settles_discarded_input_or_the_committed_batch() {
        let (hub, _rx) = test_hub();
        let entry = hub.register("s1");
        for kind in [
            None,
            Some("user_message_committed"),
            Some("user_messages_dropped"),
        ] {
            let mut rx = entry.arm_turn("local".into()).unwrap();
            let mut interrupted = control("interrupted", "http");
            if let Some(kind) = kind {
                hub.dispatch(control(kind, "local"));
            } else if let WingEvent::Interrupted {
                dropped_request_ids,
                ..
            } = &mut interrupted
            {
                dropped_request_ids.push("local".into());
            }
            hub.dispatch(interrupted);
            assert!(matches!(rx.try_recv(), Ok(WingEvent::Interrupted { .. })));
            entry.disarm();
        }
    }

    /// 测试用 hub：不启泵（事件流由测试自己投递），HTTP 客户端只构造不连网。
    ///
    /// 出站接收端由调用方持有并保持存活——否则「发送失败」会来自队列关闭，
    /// 掩盖我们要断言的那条路径（事件流已死）。
    fn test_hub() -> (Arc<SessionHub>, mpsc::Receiver<ClientRequest>) {
        let http = GatewayApiClient::new("http://127.0.0.1:9", None)
            .expect("reqwest client builds without a server");
        SessionHub::new_unstarted(http, "client-test".into())
    }

    /// 轮询一个可观测条件，直到它成立（**零真实时间**：只让出执行权）。
    ///
    /// 用来替代「睡一小会儿等某事发生」：条件成立是确定性的同步点，睡眠只是赌。调用方
    /// 负责保证条件终将成立——本仓库的用例都在同一进程内的状态上等（`yield_now` 足以让
    /// 被 spawn 的任务推进到它的下一个 await 点）。`what` 是失败文案（条件不成立时说明
    /// 在等什么）。
    async fn await_until(mut done: impl FnMut() -> bool, what: &str) {
        for _ in 0..AWAIT_UNTIL_YIELDS {
            if done() {
                return;
            }
            tokio::task::yield_now().await;
        }
        panic!("{what}: still not true after {AWAIT_UNTIL_YIELDS} yields");
    }

    /// 测试用 hub，HTTP 指向一个「接受连接后立刻关闭」的本地监听。
    ///
    /// 用于 `close_session` 这类**真的会发 HTTP** 的路径：失败快速且确定（不依赖
    /// 9 端口/代理环境），断言只落在内存回收上（HTTP 是 best-effort，本来就不该影响结果）。
    async fn hub_with_dead_http() -> (Arc<SessionHub>, mpsc::Receiver<ClientRequest>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind loopback");
        let addr = listener.local_addr().expect("local addr");
        tokio::spawn(async move {
            while listener.accept().await.is_ok() {
                // 连接随上层 drop 立刻关闭：请求在拿到响应前失败。
            }
        });
        let http =
            GatewayApiClient::new(format!("http://{addr}"), None).expect("reqwest client builds");
        SessionHub::new_unstarted(http, "client-test".into())
    }

    /// 测试用 hub，HTTP 指向一个「记录请求行」的极简监听：首次订阅回 500（触发回滚），
    /// 其余路径 200。用来观察「发不发 HTTP / 发的是哪条路径」。
    ///
    /// 桩一条连接只服务一个请求，所以响应必须带 `Connection: close`：不带的话客户端会按
    /// HTTP/1.1 的默认语义把这条连接放回复用池，下一条请求打在对端已关闭的 socket 上——
    /// 请求没到桩，`lines` 里就少一行，断言与"产品少发了一条"无法区分。
    ///
    /// 返回的 `Arc<Mutex<Vec<String>>>` 是请求行（`"POST /api/session/… HTTP/1.1"`）。
    async fn hub_with_recording_http() -> (
        Arc<SessionHub>,
        mpsc::Receiver<ClientRequest>,
        Arc<Mutex<Vec<String>>>,
    ) {
        recording_http_failure("/api/session/subscribe").await
    }

    async fn recording_http_failure(
        fail_path: &'static str,
    ) -> (
        Arc<SessionHub>,
        mpsc::Receiver<ClientRequest>,
        Arc<Mutex<Vec<String>>>,
    ) {
        let fail_once = Arc::new(AtomicBool::new(true));
        use tokio::io::AsyncReadExt as _;
        use tokio::io::AsyncWriteExt as _;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind loopback");
        let addr = listener.local_addr().expect("local addr");
        let lines: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let recorded = Arc::clone(&lines);
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let recorded = Arc::clone(&recorded);
                let fail_once = Arc::clone(&fail_once);
                tokio::spawn(async move {
                    let mut head = Vec::new();
                    let mut buf = [0u8; 1024];
                    while !head.windows(4).any(|window| window == b"\r\n\r\n") {
                        match stream.read(&mut buf).await {
                            Ok(0) | Err(_) => break,
                            Ok(n) => head.extend_from_slice(&buf[..n]),
                        }
                    }
                    let line = String::from_utf8_lossy(&head)
                        .lines()
                        .next()
                        .unwrap_or_default()
                        .to_string();
                    if line.is_empty() {
                        return;
                    }
                    let fail = line.contains(fail_path) && fail_once.swap(false, Ordering::SeqCst);
                    recorded.lock().expect("request lines").push(line);
                    let (status, body) = if fail {
                        (
                            "500 Internal Server Error",
                            r#"{"error":"boom","detail":"subscribe failed"}"#,
                        )
                    } else {
                        ("200 OK", r#"{"ok":true}"#)
                    };
                    let response = format!(
                        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\n\
                         Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = stream.write_all(response.as_bytes()).await;
                    let _ = stream.flush().await;
                    let _ = stream.shutdown().await;
                });
            }
        });
        let http =
            GatewayApiClient::new(format!("http://{addr}"), None).expect("reqwest client builds");
        let (hub, outbound_rx) = SessionHub::new_unstarted(http, "client-test".into());
        (hub, outbound_rx, lines)
    }

    /// `sync_session` fixture（回放快照）。
    fn sync_event(session_id: &str) -> WingEvent {
        serde_json::from_value(json!({
            "type": "sync_session",
            "session_id": session_id,
            "status": "idle",
            "messages": [{"role": "user", "content": "hi"}],
            "pending_user_messages": [],
            "agent": {"model_name": "test"},
            "events": [],
            "created_at": "2026-01-01T00:00:00+00:00",
            "request_id": "req-sync",
        }))
        .expect("sync fixture decodes")
    }

    /// 带 tool_call_id 的 `tool_call_stream` fixture（建一张卡片）。
    fn tool_stream(id: &str) -> WingEvent {
        serde_json::from_value(json!({
            "type": "tool_call_stream",
            "tool_call_id": id,
            "tool_name": "Edit",
            "created_at": "2026-01-01T00:00:00+00:00",
            "session_id": "s1",
            "request_id": "req-tool",
        }))
        .expect("tool fixture decodes")
    }

    #[test]
    fn entry_without_consumer_drops_events() {
        let entry = SessionEntry::new("s1");
        assert!(!entry.is_armed());
        assert!(!entry.has_turn_in_flight());
        assert!(!entry.deliver(event("s1")), "no consumer → dropped");
    }

    /// `close` 的决定与 arm 在同一把锁上串行化：决定之后 arm 一律拒绝（含「复查通过 →
    /// 决定落地 → 还是 arm 了」的窗口），两种 arm 形态都算。
    #[test]
    fn arm_refuses_after_the_close_decision() {
        let entry = SessionEntry::new("s1");
        entry.mark_closing();
        assert!(
            entry.arm_turn("req-1".into()).is_none(),
            "prompt arm 必须被拒"
        );
        assert!(entry.arm_attached().is_none(), "挂载 arm 必须被拒");
        assert!(!entry.is_armed(), "拒绝 = 没有消费者");
    }

    #[test]
    fn armed_entry_delivers_events_in_order() {
        let entry = SessionEntry::new("s1");
        let mut rx = entry.arm_turn("req-1".into()).expect("armed");
        assert!(entry.is_armed());
        assert!(entry.has_turn_in_flight(), "轮次 armed ≠ 挂载 armed（N3）");
        assert!(entry.deliver(event("s1")));
        assert!(entry.deliver(event("s1")));
        assert_eq!(rx.try_recv().expect("first event").event_type(), "text");
        assert_eq!(rx.try_recv().expect("second event").event_type(), "text");
        entry.disarm();
        assert!(!entry.is_armed());
        assert!(!entry.has_turn_in_flight());
        assert!(!entry.deliver(event("s1")), "disarmed → dropped again");
    }

    #[test]
    fn rejected_ask_answer_logs_the_request_without_ending_the_turn() {
        use std::io::Read as _;

        let (hub, _outbound) = test_hub();
        let entry = hub.register("s1");
        let mut events = entry.arm_turn("req-1".into()).unwrap();
        let meta = event("s1").meta().unwrap().clone();
        let (mut log, writer) = std::io::pipe().unwrap();
        let subscriber = tracing_subscriber::fmt()
            .with_ansi(false)
            .with_max_level(tracing::Level::WARN)
            .with_writer(move || writer.try_clone().unwrap())
            .finish();
        tracing::subscriber::with_default(subscriber, || {
            hub.dispatch(WingEvent::Error {
                message: "no active feedback waiter".into(),
                status_code: 400,
                error_code: Some(FEEDBACK_WAITER_INACTIVE.into()),
                detail: None,
                meta: meta.clone(),
            });
        });
        hub.dispatch(control("turn_result", "req-1"));
        assert!(matches!(
            events.try_recv(),
            Ok(WingEvent::TurnResult { .. })
        ));
        assert!(events.is_empty());

        let mut output = String::new();
        log.read_to_string(&mut output).unwrap();
        assert!(output.contains("acp: ask answer rejected"), "{output}");
        assert!(output.contains("request_id=req-1"), "{output}");
        assert!(output.contains("no active feedback waiter"), "{output}");
    }

    #[test]
    fn input_sync_broadcasts_leave_capacity_for_acp_turn_events() {
        let (hub, _outbound) = test_hub();
        let entry = hub.register("s1");
        let mut events = entry.arm_turn("req-1".into()).unwrap();
        let meta = event("s1").meta().unwrap().clone();
        let broadcasts = [
            WingEvent::UserMessageQueued {
                message: crate::protocol::QueuedUserMessage {
                    origin_request_id: "request".into(),
                    content: "text".into(),
                    media: vec![],
                    sender: None,
                    origin_session_id: None,
                },
                meta: meta.clone(),
            },
            WingEvent::UserMessageCommitted {
                message_uuid: "message".into(),
                origin_request_ids: vec!["request".into()],
                content: "text".into(),
                media: vec![],
                sender: None,
                origin_session_id: None,
                meta: meta.clone(),
            },
            WingEvent::UserMessagesDropped {
                origin_request_ids: vec!["other-request".into()],
                meta: meta.clone(),
            },
        ];
        for _ in 0..events.max_capacity() {
            for broadcast in &broadcasts {
                hub.dispatch(broadcast.clone());
            }
        }
        hub.dispatch(control("turn_result", "req-1"));
        assert!(matches!(
            events.try_recv(),
            Ok(WingEvent::TurnResult { .. })
        ));
        assert!(events.is_empty());
    }

    /// close 的回收与排队中的 prompt：条目被回收后，排队者拿到 gate 必须
    /// 得到 `UnknownSession`——否则它会被抽掉事件通道、以误导性的「事件流终止」收场
    /// （消息已投递网关，后端照常起轮）。
    #[tokio::test]
    async fn queued_prompt_after_entry_removal_is_unknown_session() {
        let (hub, _outbound) = test_hub();
        let sid = "session-close-race";
        let (entry, _) = hub.entry_or_register(sid);
        // 占住 gate（模拟在途轮次 / 挂载）。
        let gate = Arc::clone(&entry.gate).lock_owned().await;
        let queued = {
            let hub = Arc::clone(&hub);
            let sid = sid.to_string();
            tokio::spawn(async move { hub.begin_turn(&sid, "queued").await })
        };
        // 让排队者先取到条目、卡在 gate 上（即便没赶上，下面的断言同样成立）。
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        hub.remove_entry(sid); // close 的回收一步
        drop(gate);
        let result = queued.await.expect("queued task joins");
        assert!(
            matches!(result, Err(HubError::UnknownSession(_))),
            "排队者必须得到 UnknownSession，实际 {:?}",
            result.as_ref().err(),
        );
    }

    /// 排队者先拿到 gate 的排序（tokio Mutex 是 FIFO）：close 的有界回收会抽掉它的
    /// 通道，所以「回收决定」必须先行——排队者拿到 gate 时看到标记即拒绝，而不是等一条
    /// 永远不会到来的事件流（消息已投递、后端照常起轮）。
    #[tokio::test]
    async fn queued_prompt_after_close_decision_is_unknown_session() {
        let (hub, _outbound) = test_hub();
        let sid = "session-close-fifo";
        let (entry, _) = hub.entry_or_register(sid);
        let gate = Arc::clone(&entry.gate).lock_owned().await;
        let queued = {
            let hub = Arc::clone(&hub);
            let sid = sid.to_string();
            tokio::spawn(async move { hub.begin_turn(&sid, "queued").await })
        };
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        // close 在**有界等待之前**落的那一步。
        entry.mark_closing();
        drop(gate);
        let result = queued.await.expect("queued task joins");
        assert!(
            matches!(result, Err(HubError::UnknownSession(_))),
            "排队者必须得到 UnknownSession，实际 {:?}",
            result.as_ref().err(),
        );
    }

    /// `close` 的决定先于有界等待落地：在途轮次还占着 gate 时，条目必须已经带标记。
    #[tokio::test]
    async fn close_marks_the_entry_before_waiting_for_the_gate() {
        let (hub, _outbound) = hub_with_dead_http().await;
        let sid = "session-close-marks";
        let (entry, _) = hub.entry_or_register(sid);
        let turn = hub.begin_turn(sid, "in flight").await.expect("turn arms");
        assert!(!entry.is_closing(), "初始未关闭");
        let closing = {
            let hub = Arc::clone(&hub);
            let sid = sid.to_string();
            tokio::spawn(async move { hub.close_session(&sid).await })
        };
        // 轮次还占着 gate（close 卡在有界等待里）：标记必须已经可见。
        await_until(
            || entry.is_closing(),
            "close 未在有界等待前落「正在关闭」标记",
        )
        .await;
        assert!(matches!(
            hub.close_session(sid).await,
            Err(HubError::Gateway(_))
        ));
        drop(turn);
        assert!(closing.await.expect("close task joins").is_err());
        assert!(!hub.knows(sid), "退订与恢复都失败后允许重新加载");
        hub.close_session(sid).await.unwrap();
    }

    #[tokio::test]
    async fn failed_unsubscribe_restores_the_live_route_before_reopening() {
        let (hub, _outbound, lines) = recording_http_failure("/api/session/unsubscribe").await;
        hub.register("s1");

        assert!(matches!(
            hub.close_session("s1").await,
            Err(HubError::Gateway(_))
        ));
        assert!(lines.lock().unwrap()[1].starts_with("POST /api/session/subscribe"));
        drop(hub.begin_turn("s1", "still open").await.unwrap());
        hub.close_session("s1").await.unwrap();
        assert!(!hub.knows("s1"));
    }

    #[tokio::test]
    async fn a_timed_out_close_keeps_the_session_usable() {
        let (hub, _outbound, lines) = hub_with_recording_http().await;
        let entry = hub.register("s1");
        let gate = entry.gate.lock().await;
        assert!(matches!(
            hub.close_session("s1").await,
            Err(HubError::Timeout(_))
        ));
        drop(gate);
        assert!(lines.lock().unwrap().is_empty());
        drop(hub.begin_turn("s1", "retry").await.unwrap());
        hub.close_session("s1").await.unwrap();
    }

    /// `session/load` 排在 close 之后：挂载一个正在关闭的条目会以「快照超时」收场，
    /// 且 `created == false` 的回滚会跳过 unsubscribe（把会话钉在网关内存里）——直接拒绝。
    #[tokio::test]
    async fn attach_on_a_closing_session_is_unknown_session() {
        let (hub, _outbound) = hub_with_dead_http().await;
        let sid = "session-attach-closing";
        let (entry, _) = hub.entry_or_register(sid);
        entry.mark_closing();
        let result = hub.attach_session(sid).await;
        assert!(
            matches!(result, Err(HubError::UnknownSession(_))),
            "关闭中的会话不得再挂载，实际 {:?}",
            result.as_ref().err(),
        );
    }

    #[test]
    fn disarm_releases_queued_events_with_the_receiver() {
        let entry = SessionEntry::new("s1");
        let rx = entry.arm_turn("req-1".into()).expect("armed");
        entry.deliver(event("s1"));
        drop(rx);
        // 接收端没了 → 投递退化为「无消费者」，不 panic。
        assert!(!entry.deliver(event("s1")));
    }

    #[test]
    fn tool_state_survives_between_turns_of_the_same_entry() {
        let entry = SessionEntry::new("s1");
        // 第一轮：创建卡片。
        let stream: WingEvent = serde_json::from_value(json!({
            "type": "tool_call_stream",
            "tool_call_id": "tc1",
            "tool_name": "Edit",
            "created_at": "c", "session_id": "s1", "request_id": "r",
        }))
        .expect("fixture decodes");
        assert_eq!(entry.updates_for(&stream).len(), 1);
        // 第二轮（同一会话条目）：同一 id 不再创建。
        assert!(entry.updates_for(&stream).is_empty());
    }

    /// 底层投递只报告失败，由分流器决定影响范围。
    #[test]
    fn a_full_event_channel_reports_backpressure_without_blocking() {
        let entry = SessionEntry::new("s1");
        let mut rx = entry.arm_turn("req-1".into()).expect("armed");
        for i in 0..EVENT_BUFFER {
            assert!(entry.deliver(event("s1")), "buffered event {i} must fit");
        }
        assert!(
            !entry.deliver(event("s1")),
            "a full buffer must drop (warn) rather than block the pump"
        );
        // 消费一条之后又能投递。
        rx.try_recv().expect("one buffered event");
        assert!(entry.deliver(event("s1")));
    }

    /// N-1：`stream_dead()` 是给在途 ask 的等待信号——置位前不返回、置位后立刻返回。
    #[tokio::test]
    async fn stream_dead_signal_wakes_waiters_and_is_sticky() {
        let (hub, _outbound_rx) = test_hub();
        assert!(
            tokio::time::timeout(Duration::from_millis(20), hub.stream_dead())
                .await
                .is_err(),
            "还活着的事件流不该唤醒等待者"
        );

        hub.mark_stream_dead();
        tokio::time::timeout(Duration::from_millis(20), hub.stream_dead())
            .await
            .expect("置位后立刻返回");

        // 粘性：后来的等待者（以及重复调用）立刻返回。
        hub.mark_stream_dead();
        tokio::time::timeout(Duration::from_millis(20), hub.stream_dead())
            .await
            .expect("已死是粘性状态");
    }

    /// 事件流已死时，新一轮 prompt 立刻失败——绝不 arm 一个「没人投递」的 turn。
    #[tokio::test]
    async fn turn_on_a_dead_stream_fails_fast() {
        let (hub, _outbound_rx) = test_hub();
        let entry = hub.register("s1");

        // 对照组：健康的事件流正常 arm 并正常收刀。
        let turn = hub
            .begin_turn("s1", "hi")
            .await
            .expect("a healthy stream arms");
        assert_eq!(turn.session_id(), "s1");
        assert!(entry.has_turn_in_flight());
        drop(turn);
        assert!(!entry.is_armed());

        // WS 断开（pump 退出前置位）之后：
        hub.mark_stream_dead();
        let err = match hub.begin_turn("s1", "hi").await {
            Ok(_) => panic!("a dead stream must fail fast"),
            Err(err) => err,
        };
        assert_eq!(err, HubError::Disconnected);
        assert!(
            !entry.is_armed(),
            "绝不能留下 armed 却无人投递的 turn（客户端会只看到连接消失）"
        );

        // 同一个标记也挡住「签发永远收不到事件的会话」。
        let err = hub
            .new_session(NewSessionParams {
                workspace: PathBuf::from("/tmp"),
                defaults: Default::default(),
            })
            .await
            .err()
            .expect("session/new on a dead stream must fail fast");
        assert_eq!(err, HubError::Disconnected);
    }

    #[test]
    fn hub_error_display_is_human_readable() {
        assert_eq!(
            HubError::UnknownSession("s1".into()).to_string(),
            "unknown session: s1"
        );
        assert_eq!(
            HubError::Gateway("500".into()).to_string(),
            "gateway request failed: 500"
        );
        assert_eq!(
            HubError::Disconnected.to_string(),
            "gateway connection lost"
        );
        assert_eq!(
            HubError::Timeout("snapshot".into()).to_string(),
            "timed out: snapshot"
        );
    }

    // ---- 挂载（session/load · session/resume） ----

    #[tokio::test]
    async fn attach_registers_an_unknown_session_and_arms_it() {
        let (hub, _outbound_rx) = test_hub();
        let (mut attached, _) = hub.attach_session("s1").await.expect("attach");
        assert_eq!(attached.session_id(), "s1");
        assert!(
            hub.knows("s1"),
            "挂载把会话放进表里（后续 begin_turn 依赖它）"
        );

        let entry = hub.entry("s1").expect("entry is registered");
        assert!(entry.is_armed(), "挂载期间 armed：同会话 prompt 排队等挂载");
        assert!(
            !entry.has_turn_in_flight(),
            "挂载不是在途轮次（close/cancel 不该据此发 interrupt）"
        );
        assert!(entry.deliver(event("s1")), "armed：事件投递到挂载句柄");

        // 非 sync_session 的帧被跳过（回放只吃快照）→ 窗口耗尽超时。
        let err = attached
            .read_snapshot(Duration::from_millis(20))
            .await
            .expect_err("no snapshot arrived");
        match err {
            HubError::Timeout(detail) => {
                assert!(
                    detail.contains("sync_session"),
                    "诊断要指明缺什么：{detail}"
                );
            }
            other => panic!("expected Timeout, got {other}"),
        }

        // Drop = 卸载（disarm，回到空闲语义）。
        drop(attached);
        assert!(!entry.is_armed());
    }

    #[tokio::test]
    async fn read_snapshot_returns_the_sync_session_frame() {
        let (hub, _outbound_rx) = test_hub();
        let entry = hub.register("s1");
        let (mut attached, _) = hub.attach_session("s1").await.expect("attach");

        let initial = sync_event("s1");
        let WingEvent::SyncSession(mut refresh) = initial.clone() else {
            unreachable!()
        };
        refresh.messages.clear();
        hub.dispatch(WingEvent::SessionHistoryRefreshed(refresh));
        assert!(matches!(
            attached.rx.try_recv(),
            Ok(WingEvent::SessionHistoryRefreshed(_))
        ));

        let WingEvent::SyncSession(mut rewind) = initial.clone() else {
            unreachable!()
        };
        rewind.agent = None;
        rewind.messages.clear();
        hub.dispatch(WingEvent::SyncSession(rewind));
        // 快照之前混进来的实时帧不能污染回放。
        entry.deliver(event("s1"));
        hub.dispatch(initial);

        let snapshot = attached
            .read_snapshot(Duration::from_secs(1))
            .await
            .expect("snapshot arrives");
        match &snapshot {
            WingEvent::SyncSession(SessionSnapshot {
                messages, events, ..
            }) => {
                assert_eq!(messages.len(), 1, "messages 原样带出（回放素材）");
                assert_eq!(messages[0]["role"], "user");
                assert!(events.is_empty());
            }
            other => panic!("expected sync_session, got {}", other.event_type()),
        }
    }

    #[tokio::test]
    async fn attach_and_subscribe_rolls_back_when_subscribe_fails() {
        // 订阅失败 = 这个会话在本进程里永远收不到事件（prompt 会静默挂起）：
        // 必须回滚条目，而不是留一个「在表但没订阅」的半截会话。
        let (hub, _outbound_rx) = hub_with_dead_http().await;
        let err = match hub.attach_and_subscribe("s1", true).await {
            Ok(_) => panic!("subscribe must fail against a dead gateway"),
            Err(err) => err,
        };
        assert!(
            matches!(err, HubError::Gateway(_)),
            "订阅失败原样上报：{err}"
        );
        assert!(
            !hub.knows("s1"),
            "订阅失败必须回滚条目（不留收不到事件的会话）"
        );
    }

    /// 新建条目的回滚 = 回收条目 **且** best-effort 撤销网关侧订阅
    /// （subscribe 是「先建路由后应答」，不撤会把会话钉在网关内存里）。
    #[tokio::test]
    async fn a_fresh_entry_rolls_back_and_unsubscribes() {
        let (hub, _outbound_rx, lines) = hub_with_recording_http().await;
        let Err(err) = hub.attach_and_subscribe("s1", true).await else {
            panic!("订阅必须失败（假网关对 /api/session/subscribe 回 500）");
        };
        assert!(matches!(err, HubError::Gateway(_)), "错误原样上报：{err}");
        assert!(!hub.knows("s1"), "新建条目必须回收");

        let lines = lines.lock().expect("request lines").clone();
        assert_eq!(lines.len(), 2, "subscribe + 回滚 unsubscribe：{lines:?}");
        assert!(
            lines[0].starts_with("POST /api/session/subscribe"),
            "{lines:?}"
        );
        assert!(
            lines[1].starts_with("POST /api/session/unsubscribe"),
            "回滚必须撤销网关侧订阅（N2）：{lines:?}"
        );
    }

    /// 重复挂载（条目已存在）失败时**保留**既有条目与卡片记忆，
    /// 且**不**撤销它的健康订阅——一次失败的重复挂载不该把它打坏。
    #[tokio::test]
    async fn a_failed_re_attach_keeps_the_existing_entry_and_its_subscription() {
        let (hub, _outbound_rx, lines) = hub_with_recording_http().await;
        let entry = hub.register("s1");
        assert_eq!(entry.updates_for(&tool_stream("tc1")).len(), 1);

        let Err(err) = hub.attach_and_subscribe("s1", true).await else {
            panic!("订阅必须失败（假网关对 /api/session/subscribe 回 500）");
        };
        assert!(matches!(err, HubError::Gateway(_)), "错误原样上报：{err}");

        assert!(hub.knows("s1"), "既有条目必须保留（N1）");
        let kept = hub.entry("s1").expect("entry");
        assert!(Arc::ptr_eq(&kept, &entry), "保留的是同一个条目");
        assert!(
            entry.updates_for(&tool_stream("tc1")).is_empty(),
            "卡片记忆随条目保留"
        );
        assert!(!entry.is_armed(), "失败路径要把本次挂载的通道卸下");

        let lines = lines.lock().expect("request lines").clone();
        assert_eq!(lines.len(), 1, "不撤销既有订阅（N2）：{lines:?}");
        assert!(
            lines[0].starts_with("POST /api/session/subscribe"),
            "{lines:?}"
        );
    }

    /// 挂载窗口没有后端轮次——`session/cancel` 不该向网关发 interrupt；
    /// 真有一轮 prompt 在途时才发（本测试同时钉住正反两面）。
    #[tokio::test]
    async fn cancel_only_interrupts_when_a_turn_is_in_flight() {
        let (hub, mut outbound_rx, lines) = hub_with_recording_http().await;
        hub.register("s1");
        let (attached, _) = hub.attach_session("s1").await.expect("attach");

        hub.request_cancel("s1");
        // 有界静默：旧实现（只看 is_active）会在这里发出 interrupt。
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(
            lines.lock().expect("request lines").is_empty(),
            "挂载窗口（无在途轮次）不该发 interrupt：{:?}",
            lines.lock().expect("request lines")
        );

        // 对照组：真有一轮 prompt 在途，cancel 必须发 interrupt。
        drop(attached);
        let turn = hub.begin_turn("s1", "hi").await.expect("turn arms");
        hub.request_cancel("s1");
        let ClientRequest { request_id, .. } = outbound_rx.recv().await.unwrap();
        hub.dispatch(control("turn_result", "other"));
        assert!(lines.lock().unwrap().is_empty());
        hub.dispatch(control("user_message_committed", &request_id));
        let mut turn = turn;
        let poll = turn.next_event(&hub);
        tokio::pin!(poll);
        assert!(
            tokio::time::timeout(Duration::from_millis(100), &mut poll)
                .await
                .is_err()
        );
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while lines.lock().expect("request lines").is_empty() {
            assert!(
                tokio::time::Instant::now() < deadline,
                "在途轮次的 cancel 必须发 interrupt"
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(
            lines.lock().expect("request lines")[0].starts_with("POST /api/session/interrupt"),
            "{:?}",
            lines.lock().expect("request lines")
        );
    }

    /// 挂载窗口的 `close` 不发 interrupt——但等挂载收口后
    /// 照常回收（unsubscribe + release）。
    #[tokio::test]
    async fn close_during_a_mount_window_does_not_interrupt() {
        let (hub, _outbound_rx, lines) = hub_with_recording_http().await;
        let entry = hub.register("s1");
        let (attached, _) = hub.attach_session("s1").await.expect("attach");

        let closer = {
            let hub = Arc::clone(&hub);
            tokio::spawn(async move { hub.close_session("s1").await })
        };
        // 确定性同步点：`mark_closing` 落在**有界等待之前**，所以「标记可见」== 「close
        // 已经决定回收、接下来只会排在 gate 上」。等它出现再放掉挂载窗口——用睡眠代替它
        // 会让这条用例在慢机器上悄悄退化成"close 发生在挂载窗口之后"。
        await_until(|| entry.is_closing(), "close 未在放掉挂载窗口前决定回收").await;
        drop(attached);
        closer.await.expect("close task").expect("unsubscribe");

        let lines = lines.lock().expect("request lines").clone();
        assert!(
            !lines
                .iter()
                .any(|line| line.contains("/api/session/interrupt")),
            "挂载窗口的 close 不该发 interrupt：{lines:?}"
        );
        assert!(
            lines
                .iter()
                .any(|line| line.contains("/api/session/unsubscribe")),
            "close 仍要撤销订阅：{lines:?}"
        );
        assert!(
            lines
                .iter()
                .any(|line| line.contains("/api/session/release")),
            "close 仍要 release：{lines:?}"
        );
        assert!(!hub.knows("s1"), "close 回收条目");
    }

    #[tokio::test]
    async fn dispatch_routes_a_sync_session_to_the_armed_entry() {
        // 回归（smoke 实测）：`sync_session` 的 session_id 是**具名字段**，
        // 不在 flattened meta 里——`dispatch` 若按 meta 取 id 会把它当全局事件丢掉，
        // 回放永远等不到快照。这里直接从分流入口投递，锁住这条路径。
        let (hub, _outbound_rx) = test_hub();
        hub.register("s1");
        let (mut attached, _) = hub.attach_session("s1").await.expect("attach");
        hub.dispatch(sync_event("s1"));
        let snapshot = attached
            .read_snapshot(Duration::from_secs(1))
            .await
            .expect("sync_session 必须经分流到达挂载句柄");
        assert!(matches!(snapshot, WingEvent::SyncSession(_)));
    }

    #[tokio::test]
    async fn read_snapshot_reports_a_dead_event_stream() {
        let (hub, _outbound_rx) = test_hub();
        let entry = hub.register("s1");
        let (mut attached, _) = hub.attach_session("s1").await.expect("attach");

        // WS 断开 / hub 收尾：通道被卸下 → 快照不会来了，立刻可诊断地失败。
        entry.disarm();
        let err = attached
            .read_snapshot(Duration::from_secs(1))
            .await
            .expect_err("dead stream");
        assert_eq!(err, HubError::Disconnected);
    }

    #[tokio::test]
    async fn attach_on_a_dead_stream_fails_fast() {
        let (hub, _outbound_rx) = test_hub();
        hub.stream_dead.store(true, Ordering::SeqCst);
        let err = match hub.attach_session("s1").await {
            Ok(_) => panic!("a dead stream must fail fast"),
            Err(err) => err,
        };
        assert_eq!(err, HubError::Disconnected);
        assert!(!hub.knows("s1"), "死流上不挂载、也不入表");
    }

    /// 死流在「入表之后、arm 之前」才被置位时，第二道复查必须把本次
    /// **新建**的条目录回滚——否则会话表里留一个收不到事件的半截会话。
    ///
    /// 窗口是**构造**出来的（不是竞速）：先扣住 hub 的 `state` 锁——`entry_or_register`
    /// 的必经点。`attach_session` 必然已经过了第一道死流检查（此刻还是 false）、还没
    /// 建条目；放锁前把 `stream_dead` 置位，任务继续后就会在第二道复查命中。
    #[tokio::test(flavor = "multi_thread")]
    async fn attach_on_a_stream_that_dies_while_queued_rolls_back_the_new_entry() {
        let (hub, _outbound_rx) = test_hub();
        let state_guard = hub.state.lock().expect("hub state lock");
        let attach = {
            let hub = Arc::clone(&hub);
            tokio::spawn(async move { hub.attach_session("s1").await })
        };
        // 有界等待：让 attach 任务走到 `state` 锁上（第一道检查已通过）。用阻塞
        // sleep：`state_guard` 是 std 锁，不能跨 await 持有（clippy
        // `await_holding_lock`）；multi-thread runtime 的其它 worker 照常跑任务。
        std::thread::sleep(Duration::from_millis(50));
        hub.stream_dead.store(true, Ordering::SeqCst);
        drop(state_guard);

        let err = match attach.await.expect("attach task") {
            Ok(_) => panic!("a dead stream must fail"),
            Err(err) => err,
        };
        assert_eq!(err, HubError::Disconnected);
        assert!(
            !hub.knows("s1"),
            "死流早退必须回滚本次新建的条目（N3）：不留收不到事件的半截会话"
        );
    }

    #[tokio::test]
    async fn replay_writes_into_the_session_card_memory() {
        let (hub, _outbound_rx) = test_hub();
        let entry = hub.register("s1");
        let (attached, _) = hub.attach_session("s1").await.expect("attach");

        let value = json!({
            "type": "sync_session",
            "session_id": "s1",
            "status": "idle",
            "messages": [{
                "role": "assistant",
                "content": "改了一处",
                "tool_calls": [{"id": "tc1", "name": "Edit", "arguments": {"path": "a.rs"}}],
            }],
            "pending_user_messages": [],
            "events": [],
            "created_at": "c",
            "request_id": "r",
        });
        let snapshot: WingEvent = serde_json::from_value(value).expect("fixture decodes");
        let updates = attached.replay_updates(&snapshot);
        assert_eq!(updates.len(), 2, "文本块 + 工具卡片创建");

        // 卡片记忆落在会话条目上：回放建过的 id 在实时路径上是「已创建」。
        assert!(
            entry.updates_for(&tool_stream("tc1")).is_empty(),
            "回放与实时共用同一份 ToolCards"
        );
        assert_eq!(
            entry.updates_for(&tool_stream("tc2")).len(),
            1,
            "回放之后的新 id 仍会创建卡片"
        );
    }

    // ---- 回收（session/close） ----

    #[tokio::test]
    async fn close_drops_the_entry_and_releases_the_card_memory() {
        let (hub, _outbound_rx, _lines) = hub_with_recording_http().await;
        let entry = hub.register("s1");

        // 先把会话级卡片记忆填上（同一 id 只创建一次 = 记忆已生效）。
        assert_eq!(entry.updates_for(&tool_stream("tc1")).len(), 1);
        assert!(entry.updates_for(&tool_stream("tc1")).is_empty());

        hub.close_session("s1").await.unwrap();

        assert!(!hub.knows("s1"), "close 必须回收会话表条目（N6）");
        assert!(!entry.is_armed(), "关闭后的条目不再 arm");

        // 重新挂载：同一 tool_call_id 必须重新建卡——记忆随条目一起释放了。
        let (fresh, _) = hub.entry_or_register("s1");
        assert_eq!(
            fresh.updates_for(&tool_stream("tc1")).len(),
            1,
            "close 之后卡片记忆从零开始（N6）"
        );
    }

    #[tokio::test]
    async fn close_is_idempotent_and_a_noop_for_unknown_sessions() {
        let (hub, _outbound_rx, _lines) = hub_with_recording_http().await;
        // 不认识（也从未建过）的会话：不发 HTTP、不报错、不建条目。
        hub.close_session("ghost").await.unwrap();
        hub.close_session("ghost").await.unwrap();
        assert!(!hub.knows("ghost"));

        // 建过再关：第二次是纯 no-op（同样成功）。
        hub.register("s1");
        hub.close_session("s1").await.unwrap();
        hub.close_session("s1").await.unwrap();
        assert!(!hub.knows("s1"));
    }

    #[tokio::test]
    async fn close_during_an_active_turn_cancels_then_reclaims() {
        let (hub, _outbound_rx, _lines) = hub_with_recording_http().await;
        let entry = hub.register("s1");
        let turn = hub.begin_turn("s1", "hi").await.expect("turn arms");
        assert!(entry.has_turn_in_flight());

        // close 会先按 cancel 语义处理，
        // 然后有界等 gate 归还——轮次收刀（drop）后回收。
        let closer = {
            let hub = Arc::clone(&hub);
            tokio::spawn(async move { hub.close_session("s1").await })
        };
        drop(turn);
        closer.await.expect("close task").expect("unsubscribe");

        assert!(!hub.knows("s1"), "close 在活跃轮次收口后仍要回收条目");
        assert!(!entry.is_armed());
    }

    /// 03：elicitation 门控 = 声明能力 + 未被 `-32601` 降级（降级粘性）。
    #[test]
    fn elicitation_capability_is_gated_and_sticky() {
        let (hub, _outbound_rx) = test_hub();
        // 未 initialize / 未声明 → 不支持（默认保守）。
        assert!(!hub.elicitation_form_supported());
        hub.register_client(ClientCapabilities::new(), None);
        assert!(!hub.elicitation_form_supported());

        // 声明 form 能力 → 支持（omnigent 那种「声明了 elicitation 但没有 form」也算不支持）。
        hub.register_client(
            ClientCapabilities::new().elicitation(ElicitationCapabilities::new()),
            None,
        );
        assert!(!hub.elicitation_form_supported());
        hub.register_client(
            ClientCapabilities::new().elicitation(
                ElicitationCapabilities::new().form(ElicitationFormCapabilities::new()),
            ),
            None,
        );
        assert!(hub.elicitation_form_supported());

        // `-32601` 降级：粘性——即便能力仍在声明里也不再试探；重复降级幂等。
        hub.downgrade_elicitation();
        assert!(!hub.elicitation_form_supported());
        hub.downgrade_elicitation();
        assert!(!hub.elicitation_form_supported());
        hub.register_client(
            ClientCapabilities::new().elicitation(
                ElicitationCapabilities::new().form(ElicitationFormCapabilities::new()),
            ),
            None,
        );
        assert!(
            !hub.elicitation_form_supported(),
            "降级是进程级粘性状态，重新 initialize 不该复活它"
        );
    }

    // ---- 04：模型变更中继的合并协议 ----

    #[test]
    fn model_relay_claims_are_merged_while_one_is_in_flight() {
        let entry = SessionEntry::new("s1");
        assert!(entry.claim_model_relay(), "空闲：这次由我跑");
        assert!(!entry.claim_model_relay(), "在途：合并（只置积压标记）");
        assert!(!entry.claim_model_relay(), "再来一次仍只是合并");
        assert!(entry.finish_model_relay(), "收尾发现积压 → 再跑一次");
        assert!(
            !entry.finish_model_relay(),
            "第二次收尾没有积压 → 结束（在途标记清掉）"
        );
        assert!(entry.claim_model_relay(), "回到空闲后新的变更又能认领");
        assert!(!entry.finish_model_relay(), "干净收尾不再重跑");
    }

    #[test]
    fn closed_entry_cannot_relay_into_a_new_mount() {
        let (hub, _outbound_rx) = test_hub();
        let old = hub.register("s1");
        hub.remove_entry("s1");
        assert!(!old.claim_model_relay());
        assert!(hub.register("s1").claim_model_relay());
    }

    /// 未注册客户端连接（`connect_with` 之前）时中继也必须走收尾：
    /// 否则在途标记永远挂着，此后所有模型变更都只会被合并、再也不播报。
    #[tokio::test]
    async fn relay_model_change_clears_the_in_flight_flag_without_a_client_connection() {
        let (hub, _outbound_rx) = test_hub();
        let entry = hub.register("s1");
        assert!(hub.client_connection().is_none(), "测试 hub 不注册连接");

        assert!(entry.claim_model_relay());
        entry.relay_model_change(&hub).await;
        assert!(
            entry.claim_model_relay(),
            "收尾已执行：后续变更仍能认领（标记没被挂死）"
        );
    }
}
