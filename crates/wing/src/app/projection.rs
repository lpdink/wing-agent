//! Gateway event projection lane — `WingEvent` in, chat / turn / status out.
//!
//! Every event the gateway pushes is projected into UI state here and nowhere else: this module is
//! the only place that matches on event variants. The writes are strictly "state in, state out" —
//! chat cells, turn bookkeeping, status data, modal registration. Side effects (title changes,
//! notifications, interruptions) leave through `AppIntent`s, so a projection never performs I/O
//! itself.
//!
//! Snapshots target the active subscription. Live events target the displayed session.
//!
//! Call directions: the main loop ([`super`]) calls in with every event; projections call out to
//! [`super::modal`] (ask registration). The `aside_*` family is the one place that delegates its
//! field unpacking: the card's state machine lives in [`super::aside`], which owns the claim key
//! (`request_id`) and the terminal-state rules.

use super::App;
use super::AppIntent;
use super::replay;
use super::title;
use super::turn_state;
use crate::protocol::EventMeta;
use crate::protocol::FEEDBACK_WAITER_INACTIVE;
use crate::protocol::SessionSnapshot;
use crate::protocol::WingEvent;
use crate::shared::constants::TOOL_TODO;
use crate::shared::panels::ask::AskPanel;
use crate::ui::cells::ask_msg::AskMessage;
use crate::ui::cells::diff_view::DiffView;
use crate::ui::cells::todo_msg::TodoMessage;
use crate::ui::cells::tool_call::ToolCallBlock;
use crate::ui::cells::tool_call::ToolStatus;
use crate::ui::chat_view::{ChatCell, UserMessageBody};
use crate::ui::status_bar::TurnUsage;
use crate::ui::toast::Toast;
use crate::ui::welcome::SessionFacts;
use crate::util::program_status::State;
use crate::util::title::AttentionKind;

impl App {
    /// Handle a gateway event.
    ///
    /// Events are routed through three family handlers in a fixed order; each
    /// returns `Some(event)` for "not my family" and the chain stops at the
    /// first consumer. The trailing `_ =>` fallback lives in [`Self::handle_state`]
    /// and logs at debug level.
    pub(super) fn handle_event(&mut self, event: WingEvent) {
        if let Some(session_id) = event.session_id() {
            match &event {
                WingEvent::UserMessageQueued { message, .. } => {
                    self.confirm_first_send(session_id, &message.origin_request_id);
                    self.take_local_send(session_id, &message.origin_request_id);
                }
                WingEvent::UserMessageAccepted {
                    origin_request_id, ..
                } => {
                    self.confirm_first_send(session_id, origin_request_id);
                    self.take_local_send(session_id, origin_request_id);
                }
                WingEvent::UserMessageCommitted {
                    origin_request_ids, ..
                }
                | WingEvent::UserMessagesDropped {
                    origin_request_ids, ..
                }
                | WingEvent::Interrupted {
                    dropped_request_ids: origin_request_ids,
                    ..
                } => {
                    self.settle_local_sends(
                        session_id,
                        origin_request_ids.iter().map(String::as_str),
                    );
                }
                WingEvent::Error { meta, .. } if Some(session_id) != self.session_id() => {
                    self.take_local_send(session_id, &meta.request_id);
                }
                _ => {}
            }
        }
        match event {
            WingEvent::SessionListChanged(delta) => {
                self.session_sidebar.apply_watch_delta(delta);
                self.refresh_waiting_session_placeholder();
                return;
            }
            WingEvent::SessionListReset { generation } => {
                self.session_sidebar.reset_watch(generation);
                self.refresh_waiting_session_placeholder();
                return;
            }
            WingEvent::SyncSession(snapshot) => {
                if Some(snapshot.session_id.as_str()) == self.subscription_target() {
                    self.pending_session_snapshot = None;
                    // 快照重建聊天区：攒着的通知随旧视图一起丢（它们是瞬时信号，
                    // 不属于快照里的任何一条记录）。
                    self.deferred_notices.clear();
                    self.apply_sync_session(snapshot);
                }
                return;
            }
            WingEvent::SessionHistoryRefreshed(snapshot) => {
                if self.pending_session_snapshot.is_none()
                    && Some(snapshot.session_id.as_str()) == self.session_id()
                {
                    self.deferred_notices.clear();
                    self.apply_sync_session(snapshot);
                }
                return;
            }
            _ => {}
        }
        if let Some(event_sid) = event.session_id()
            && Some(event_sid) != self.session_id()
        {
            tracing::debug!(
                event_type = %event.event_type(),
                event_session = event_sid,
                current_session = ?self.session_id(),
                "skipping event from different session"
            );
            return;
        }

        // 流式回复期间攒下的 notice 在这里落地（`Text` / `Reasoning` 之外的一切事件
        // 都是这一段流的边界）。放在会话过滤之后：别的会话的事件不该把本会话的通知
        // 提前放出来。
        if !self.deferred_notices.is_empty()
            && !matches!(event, WingEvent::Text { .. } | WingEvent::Reasoning { .. })
        {
            self.flush_deferred_notices();
        }

        tracing::debug!(event_type = %event.event_type(), "handling event");

        let Some(event) = self.handle_lifecycle(event) else {
            return;
        };
        let Some(event) = self.handle_react(event) else {
            return;
        };
        self.handle_state(event);
    }

    /// Is an assistant message still streaming into the last chat cell?
    ///
    /// A notice arriving now must not open a cell between the deltas: the next
    /// delta continues the *last* cell only when that cell is an assistant
    /// message, so an intervening cell splits one reply into two cards.
    fn streaming_assistant_open(&self) -> bool {
        self.ctx.current_assistant == Some(self.chat.len().saturating_sub(1))
            && matches!(
                self.chat.cells.last().map(|cell| cell.cell()),
                Some(ChatCell::AssistantMessage(_))
            )
    }

    /// Drop notices held back during a streaming reply into the transcript
    /// (order preserved).
    fn flush_deferred_notices(&mut self) {
        for cell in std::mem::take(&mut self.deferred_notices) {
            self.chat.push(cell);
        }
    }

    /// 生命周期族：连接 / 轮次边界 / 通知 / 错误。
    ///
    /// `Some(event)` = 这一族不消费，原样传给下一族。
    fn handle_lifecycle(&mut self, event: WingEvent) -> Option<WingEvent> {
        match event {
            // ---- Lifecycle events ----
            WingEvent::Delivered { .. } => {
                // Transport-level ack — does NOT enter working state.
                // Working is triggered by TurnStarted (agent-level event).
                tracing::debug!("message delivered");
            }
            WingEvent::TurnStarted { .. } => {
                // Agent begins processing a user message.
                // Guard: only initialize timer if not already working
                // (Ask answers may trigger a second turn within the same logical flow).
                tracing::debug!("turn started, was_working={}", self.turn.working);
                self.turn.start();
                self.turn.last_result = false;
                // Set title to working state with initial spinner frame.
                let working_title = title::title_working(
                    self.turn.spinner.frame_str(),
                    self.dir_label().as_deref(),
                );
                self.turn.last_title = Some(working_title.clone());
                self.push_intent(AppIntent::SetTitle(working_title));
                // Derive from the state rather than forcing `working`: if an
                // ask panel is somehow still queued, that is what the agent is
                // actually blocked on.
                self.sync_program_status();
            }
            // Acceptance is transport bookkeeping (the local echo is settled
            // above); the transcript moves on `queued` / `committed`.
            WingEvent::UserMessageAccepted { .. } => {}
            WingEvent::UserMessageQueued { message, .. } => {
                self.chat.queue_user_message(
                    message.origin_request_id,
                    UserMessageBody::new(message.content, message.media)
                        .with_sender(message.sender, message.origin_session_id),
                );
            }
            WingEvent::UserMessageCommitted {
                message_uuid,
                origin_request_ids,
                content,
                media,
                sender,
                origin_session_id,
                ..
            } => {
                self.chat.remove_pending(&origin_request_ids);
                self.chat.push_committed_user_message(
                    Some(message_uuid),
                    UserMessageBody::new(content, media).with_sender(sender, origin_session_id),
                );
            }
            WingEvent::UserMessagesDropped {
                origin_request_ids, ..
            } => {
                self.chat.discard_pending(&origin_request_ids);
            }
            WingEvent::Done { .. } => {
                self.finish_turn();
                self.clear_ask_state();
                // Restore idle title — but if the user is not focused and a
                // TurnResult just set an attention title (✓/⚠), preserve it
                // until the user refocuses (Focus handler restores idle).
                let had_result = std::mem::take(&mut self.turn.last_result);
                if self.focused || !had_result {
                    self.push_intent(AppIntent::SetTitle(title::title_idle(
                        self.dir_label().as_deref(),
                    )));
                }
                // Program status: a turn that ended without reporting a
                // terminal state (a `turn_result` lost across a reconnect)
                // must not leave the record claiming work. A record that
                // already says `done` / `error` — notably the `error` the
                // `Error` event just wrote — stays until replaced.
                if self.program_status.is_in_flight() {
                    self.set_program_status(State::Idle, None);
                }
            }
            WingEvent::Interrupted {
                dropped_request_ids,
                ..
            } => {
                // Only the requests the backend reports as dropped are settled;
                // inputs that arrived while the interrupt was in flight stay
                // queued for the rebuilt consumer.
                self.chat.discard_pending(&dropped_request_ids);
                self.finish_turn();
                self.clear_ask_state();
                self.show_toast(Toast::info(
                    "Agent interrupted",
                    std::time::Duration::from_secs(2),
                ));
                // Restore idle title (no BEL — user triggered this).
                self.push_intent(AppIntent::SetTitle(title::title_idle(
                    self.dir_label().as_deref(),
                )));
                // Interrupted work is idle per the spec (not done: there is no
                // result to look at).
                self.set_program_status(State::Idle, None);
            }
            WingEvent::Notice { level, message, .. } => {
                // Informational only. Deliberately does NOT call finish_turn():
                // retrying a failed LLM call means the turn is still running —
                // treating it as an error used to fake an end-of-turn in the UI
                // while the backend kept working.
                //
                // The message is rendered as it arrives. The `attempt` /
                // `max_attempts` / `retry_in_s` fields stay on the event for
                // consumers that want them structured, but the body already
                // spells the retry out (`… (1/11): …, 3s 后重试`) — appending a
                // second, English copy of the same two facts made one notice
                // say "6s 后重试" and "retrying in 6.0s" back to back.
                let text = if message.is_empty() {
                    "notice".to_string()
                } else {
                    message
                };
                let cell = if level.eq_ignore_ascii_case("warning")
                    || level.eq_ignore_ascii_case("error")
                {
                    ChatCell::WarningMessage(text)
                } else {
                    // `info` (or a level from a newer gateway we don't know):
                    // degrade to the plain system style rather than guessing.
                    ChatCell::SystemMessage(text)
                };
                // A notice can land in the middle of a streaming reply: the
                // automatic-compaction backoff notice comes from a background
                // task running alongside the main call. Pushing a cell there
                // would split one assistant message into two cards (the next
                // delta only continues a trailing assistant cell). Hold it
                // until the stream stops — see `settle_deferred_notices`.
                if self.streaming_assistant_open() {
                    self.deferred_notices.push(cell);
                } else {
                    self.chat.push(cell);
                }
            }

            WingEvent::Error {
                message,
                error_code,
                ..
            } if error_code.as_deref() == Some(FEEDBACK_WAITER_INACTIVE) => {
                self.chat.push(ChatCell::ErrorMessage(message));
            }
            WingEvent::Error { message, meta, .. } => {
                // A frame rejection is scoped to its submission. A turn error
                // may arrive through the same event with an unrelated request ID.
                let session_id = self.session_id().unwrap_or_default().to_owned();
                let original = self.take_local_send(&session_id, &meta.request_id);
                let rejected = self.chat.take_pending(&meta.request_id).or_else(|| {
                    original
                        .filter(|sent| sent.epoch == self.draft_recovery_epoch)
                        .map(|sent| std::sync::Arc::unwrap_or_clone(sent.submission))
                });
                if rejected.is_none() {
                    self.finish_turn();
                    self.clear_ask_state();
                    self.set_program_status(State::Error, Some(&message));
                    self.notify_unfocused(message.clone(), AttentionKind::Error);
                }
                self.chat.push(ChatCell::ErrorMessage(message.clone()));
                if let Some(submission) = rejected
                    && self.subscription_target() == self.session_id()
                {
                    // 与发送失败同一条回填路径（内容已经在草稿里，理由在 Error cell / toast 里）。
                    self.restore_draft(submission);
                    self.show_toast(Toast::warning(
                        format!("Not sent — {message}; draft restored"),
                        std::time::Duration::from_secs(3),
                    ));
                }
            }
            other => return Some(other),
        }
        None
    }

    /// ReAct 族：流式内容 / 工具调用 / diff / 指标 / Ask。
    ///
    /// `Some(event)` = 这一族不消费，原样传给下一族。
    fn handle_react(&mut self, event: WingEvent) -> Option<WingEvent> {
        match event {
            // ---- Reasoning events ----
            WingEvent::Reasoning { content, .. } => {
                self.chat.append_to_last_thinking(&content);
                self.ctx.current_thinking = Some(self.chat.len().saturating_sub(1));
            }

            // ---- Text events ----
            WingEvent::Text { content, .. } => {
                // 思考阶段结束：标题行从 `深度思考中` 定格成 `深度思考 4s`。
                self.chat.finish_active_thinking(std::time::Instant::now());
                self.ctx.current_thinking = None;
                self.chat.append_to_last_assistant(&content);
                self.ctx.current_assistant = Some(self.chat.len().saturating_sub(1));
                self.ctx.last_usage_target = self.ctx.current_assistant;
            }

            // ---- Tool events ----
            WingEvent::ToolCallStream {
                tool_call_id,
                tool_name,
                args_fragment,
                is_final,
                ..
            } => {
                self.chat.finish_active_thinking(std::time::Instant::now());
                self.ctx.current_thinking = None;
                self.ctx.current_assistant = None;

                if !super::draws_tool_card(&tool_name) {
                    // 没有工具卡的工具（AskUserQuestion）：思考收尾在上面已经做完。
                    return None;
                }

                if let Some(idx) = self.chat.tool_call_index(&tool_call_id) {
                    // Update existing streaming cell — O(1) append; the
                    // parse waits for the frame boundary. `is_final` forces
                    // a flush so the completed args materialize now.
                    self.chat
                        .append_tool_args_fragment_by_index(idx, &args_fragment);
                    if is_final {
                        self.chat.flush_tool_args_by_index(idx, self.palette.syntax);
                        self.chat.set_tool_status_by_index(idx, ToolStatus::Pending);
                    }
                } else {
                    // Create new streaming cell
                    let mut block = ToolCallBlock::new_streaming(tool_name, tool_call_id.clone());
                    block.append_args_fragment(&args_fragment);
                    if is_final {
                        block.flush_pending_args(self.palette.syntax);
                        block.status = ToolStatus::Pending;
                    }
                    self.chat.push(ChatCell::ToolCall(block));
                }
            }
            WingEvent::ToolCall {
                tool_name,
                tool_args,
                tool_call_id,
                ..
            } => {
                self.chat.finish_active_thinking(std::time::Instant::now());
                self.ctx.current_thinking = None;
                self.ctx.current_assistant = None;

                if !super::draws_tool_card(&tool_name) {
                    // 同上：没有工具卡。
                    return None;
                }

                if let Some(idx) = self.chat.tool_call_index(&tool_call_id) {
                    self.chat.update_tool_args_by_index(idx, tool_args);
                    self.chat.set_tool_status_by_index(idx, ToolStatus::Pending);
                } else {
                    self.chat.push(ChatCell::ToolCall(ToolCallBlock::new(
                        tool_name.clone(),
                        tool_args,
                        tool_call_id,
                    )));
                }

                tracing::debug!(tool = %tool_name, "tool call started");
            }
            WingEvent::ToolExecutionTiming {
                tool_call_id,
                timing,
                ..
            } => {
                self.chat.set_tool_execution_timing(&tool_call_id, timing);
            }
            WingEvent::ToolCallResult {
                tool_name,
                tool_args,
                tool_call_id,
                tool_result,
                tool_success,
                ..
            } => {
                // AskUserQuestion 的卡由 ask 事件负责（结算记录已经收口）：结果既不是
                // 卡，也不该走"拿到结果就移除 ask 卡"——那会把刚渲染好的问答记录删掉。
                // Bash 危险命令确认保持既有行为（它的确认卡是工具卡之外的临时卡）。
                if super::draws_tool_card(&tool_name) {
                    self.dismiss_resolved_ask(&tool_call_id);
                }
                self.handle_tool_result(
                    tool_name,
                    tool_args,
                    tool_call_id,
                    tool_result,
                    tool_success,
                );
            }

            // ---- Diff events ----
            WingEvent::DiffContent {
                path,
                old_text,
                new_text,
                old_start_line,
                new_start_line,
                tool_call_id,
                ..
            } => {
                let diff = DiffView::new(path, old_text, new_text, old_start_line, new_start_line);
                // Anchor the diff directly after the ToolCall cell that
                // produced it — concurrent edits complete out of order, so
                // appending would interleave diffs arbitrarily. Unknown id
                // (lost ToolCall event) falls back to append.
                if let Err(cell) = self
                    .chat
                    .insert_after_tool_call(&tool_call_id, ChatCell::Diff(diff))
                {
                    self.chat.push(*cell);
                }
            }

            // ---- Metrics events ----
            WingEvent::LlmCallMetrics {
                prompt_tokens,
                completion_tokens,
                cached_tokens,
                tokens_per_sec,
                first_chunk_rt_ms,
                cache_expected_tokens,
                ..
            } => {
                self.status.session_prompt_tokens += prompt_tokens;
                self.status.session_completion_tokens += completion_tokens;
                self.status.session_cached_tokens += cached_tokens;

                self.turn.usage = TurnUsage {
                    prompt_tokens,
                    completion_tokens,
                    cached_tokens,
                    tokens_per_sec,
                    ttft_ms: first_chunk_rt_ms,
                    // `None`（无参照）与 0 同义：理论水位未知。
                    cache_expected_tokens: cache_expected_tokens.unwrap_or(0).max(0),
                };

                tracing::debug!(
                    prompt_tokens,
                    completion_tokens,
                    cached_tokens,
                    tokens_per_sec,
                    first_chunk_rt_ms,
                    "LLM metrics"
                );
            }

            // ---- Ask events ----
            WingEvent::Ask {
                tool_call_id,
                questions,
                ..
            } => {
                if questions.is_empty() {
                    // Nothing to ask: an empty form would take the keyboard and
                    // answer with an empty string (an invalid option that makes
                    // the backend re-ask). Answer cancelled instead, which is
                    // what ACP does for the same payload — the waiter is
                    // resolved either way, so the turn never hangs.
                    tracing::warn!(
                        tool_call_id = %tool_call_id,
                        "ask event carries no questions; answering as cancelled"
                    );
                    self.chat.push(ChatCell::WarningMessage(
                        super::ASK_WITHOUT_QUESTIONS_WARNING.into(),
                    ));
                    self.reply_to_ask(
                        crate::shared::panels::ask::ASK_CANCEL_CONTENT.to_string(),
                        tool_call_id,
                    );
                    return None;
                }
                // Build the panel once through the same entry as replay, so the
                // cell rendering and the answerable state cannot disagree.
                let panel = AskPanel::new(tool_call_id, questions);
                let notify_text = panel.notify_text();
                self.chat
                    .push(ChatCell::Ask(AskMessage::new(panel.clone())));
                self.register_ask_panel(panel);
                // A pending ask is what the agent is blocked on.
                self.sync_program_status();
                self.notify_unfocused(notify_text, AttentionKind::Ask);
                // Bring the ask into view so the user sees it immediately and
                // understands why Up/Down now navigate the panel.
                self.chat.jump_bottom();
            }
            // ---- Ask settled (the round is over) ----
            //
            // 只渲染：不注册交互面板、不抢键盘、不通知。live 与 replay 走同一个
            // 入口（`ChatView::settle_ask`），所以已结算卡两条路径逐字节一致。
            WingEvent::AskSettled {
                tool_call_id,
                questions,
                state,
                answer,
                ..
            } => {
                self.settle_ask_card(&tool_call_id, &questions, state, answer.as_deref());
            }
            other => return Some(other),
        }
        None
    }

    /// 状态族：候选列表 / 上下文统计 / 会话状态 / 设置变更 / 快照 / 轮次结果。
    ///
    /// 兜底的 `_ =>` 在这里：新增事件类型时编译器不会提醒。四个 TUI 不消费的变体
    /// 走这一条——`AssistantTurn` / `ToolResultTurn` / `SessionInit` 是 stdio 的词汇，
    /// `CompactDone` 的数据 TUI 从 `/compact` 的 HTTP 回执拿（事件只服务 audit）。
    fn handle_state(&mut self, event: WingEvent) {
        match event {
            // ---- Candidate list events (for popup) ----
            // Note: CommandList, ModelList, AgentList, SessionList removed — now via HTTP.
            // BranchTargets is still emitted by /rewind <uuid> after execution.
            WingEvent::BranchTargets { targets, .. } => {
                self.popup.cache.branches = targets
                    .iter()
                    .map(|t| {
                        let preview =
                            crate::ui::cells::tool_call::truncate_by_chars(&t.content, 80);
                        (t.uuid.clone(), preview)
                    })
                    .collect();
                self.update_popup();
            }

            // ---- State events ----
            WingEvent::ContextStats {
                total_tokens,
                context_window_tokens,
                message_count,
                ..
            } => {
                self.status.total_tokens = total_tokens;
                if context_window_tokens > 0 {
                    self.status.context_window_tokens = context_window_tokens;
                }
                tracing::debug!(
                    total_tokens,
                    context_window_tokens,
                    message_count,
                    "context stats"
                );
            }
            WingEvent::SessionStateChanged {
                model,
                model_id,
                provider_name,
                model_display_name,
                thinking,
                reasoning_effort,
                yolo,
                title,
                agent,
                ..
            } => {
                // A model value without a declared label can mean an **old
                // gateway** (the field postdates the label that `/api/models`
                // already ships). Fall back to the local snapshot so a label
                // the user has already seen is not dropped to the raw call
                // name — with a current gateway the two agree and this is a
                // no-op. Lookup by id when there is one, by call name for
                // id-less sessions (display only, never a resolution).
                let model_display_name = match model.as_deref() {
                    Some(m) if model_display_name.is_none() => {
                        match model_id.as_deref().filter(|id| !id.trim().is_empty()) {
                            Some(id) => self.model_display_label(id),
                            None => self.model_display_label_by_name(m),
                        }
                    }
                    _ => model_display_name,
                };
                let model = model.map(|name| crate::ui::status_bar::ModelUpdate {
                    id: model_id,
                    name,
                    provider: provider_name,
                    display_name: model_display_name,
                });
                self.status.apply_session_update(
                    model,
                    agent,
                    title,
                    thinking,
                    reasoning_effort,
                    yolo,
                );
            }
            // ---- 旁路（`/btw`）：卡片的状态机在 `app::aside`，这里只按 request_id 归位。
            WingEvent::AsideStarted { .. }
            | WingEvent::AsideDelta { .. }
            | WingEvent::AsideDone { .. }
            | WingEvent::AsideFailed { .. } => {
                self.project_aside_event(event);
            }
            WingEvent::SettingsChanged { fingerprint, .. } => {
                // 面板开着 → 指纹比对（相同 = 自己刚保存的那一次；不同 = 别人改了，
                // 顶部横幅）；关着 → 丢掉设置缓存（见 `note_settings_changed`）。
                self.note_settings_changed(&fingerprint);
            }
            // ---- Turn result (rich completion data) ----
            WingEvent::TurnResult {
                subtype,
                is_error,
                duration_ms,
                num_turns,
                result,
                usage,
                ..
            } => {
                // Extract total tokens from usage JSON.
                // Note: cached_tokens is a subset of input_tokens (cache hit),
                // so total = input + output (not input + output + cached).
                let total_tokens = usage.as_ref().map(|u| {
                    let get = |key| u.get(key).and_then(|v| v.as_i64()).unwrap_or(0);
                    get("input_tokens") + get("output_tokens")
                });

                // Store turn result for Done handler consumption.
                self.turn.last_result = true;
                tracing::debug!(
                    subtype = %subtype,
                    is_error,
                    duration_ms,
                    num_turns,
                    "turn result received"
                );

                // Notify user if terminal is not focused.
                let msg = crate::util::osc9::fmt_turn_result(
                    result.as_deref(),
                    num_turns,
                    duration_ms,
                    total_tokens,
                );
                let kind = if is_error {
                    AttentionKind::Error
                } else {
                    AttentionKind::Done
                };
                self.set_program_status(
                    if is_error { State::Error } else { State::Done },
                    Some(&msg),
                );
                self.notify_unfocused(msg, kind);
            }
            _ => {
                tracing::debug!(
                    event_type = %event.event_type(),
                    "unhandled event"
                );
            }
        }
    }

    pub(super) fn adopt_session_identity(&mut self, session_id: String) -> bool {
        if self.session_id() == Some(&session_id) {
            return false;
        }
        self.view = super::draft::SessionView::session(session_id);
        self.first_send = None;
        self.popup.close_active();
        self.draft_recovery_epoch = self.draft_recovery_epoch.wrapping_add(1);
        self.status.pinned = false;
        self.push_intent(AppIntent::FetchInfo);
        self.finish_compaction();
        // 旁路卡片属于会话：换会话就没有它（它从未落盘，回不来的诚实代价）。
        self.clear_aside();
        true
    }

    pub(super) fn show_snapshot_wait(&mut self) {
        self.show_toast(Toast::info(
            "Waiting for session sync",
            std::time::Duration::from_secs(2),
        ));
    }

    pub(super) fn expire_session_snapshot(&mut self, now: tokio::time::Instant) {
        if !self
            .snapshot_deadline()
            .is_some_and(|deadline| deadline <= now)
        {
            return;
        }
        self.use_live_session();
    }

    pub(super) fn use_live_session(&mut self) {
        let Some(pending) = self.pending_session_snapshot.take() else {
            return;
        };
        self.clear_ask_state();
        self.close_model_panel();
        if self.adopt_session_identity(pending.session_id) {
            self.chat.clear();
            self.status = crate::ui::status_bar::StatusData {
                connected: self.connected,
                ..Default::default()
            };
            self.session_facts = None;
            self.turn.reset_usage();
        }
        self.history_incomplete = true;
        self.finish_turn();
        self.turn.last_result = false;
        self.push_intent(AppIntent::SetTitle(title::title_idle(
            self.dir_label().as_deref(),
        )));
        self.sync_program_status();
        self.chat.push(ChatCell::WarningMessage(
            "Session history unavailable. Showing live events. Use /sync to retry history.".into(),
        ));
    }

    /// Replace the whole view with a session snapshot (`SyncSession`).
    ///
    /// A full state replacement, not an append: clear → session facts →
    /// working state → replay in the chain order that makes diff anchoring
    /// structural (messages → uncommitted → uncommitted tools → fact events)
    /// → draft / name / agent snapshot.
    ///
    /// The working state comes from the snapshot's **status** — it is read, not
    /// inferred. A new subscriber cannot hear the past `turn_started` (a
    /// once-only live event, not replayed), and an empty uncommitted projection
    /// does not mean idle: between rounds, or while the first LLM call is still
    /// in flight, a turn runs with nothing finalized to project.
    fn apply_sync_session(&mut self, snapshot: SessionSnapshot) {
        let SessionSnapshot {
            session_id,
            messages,
            pending_user_messages,
            uncommitted,
            uncommitted_tools,
            events,
            status,
            turn_started_at,
            tool_execution_timings,
            draft,
            name,
            agent,
            usage,
            ..
        } = snapshot;
        let switched = self.adopt_session_identity(session_id);
        self.history_incomplete = false;
        // 快照是一次完整替换，而旁路卡片不在它的重放材料里（`persist=False`）：一次
        // sync 就丢掉卡片（不假装它还在）。丢弃要留一条 trace —— 用户可能正等着这张卡
        // 上的答案，静默消失不可接受。
        if self.aside_card().is_some() {
            tracing::debug!(
                session_id = %self.session_id().unwrap_or_default(),
                "dropping the aside card on a session snapshot"
            );
        }
        self.clear_aside();

        // The snapshot states the queue: settle the optimistic sends it covers
        // and rebuild the view from it in one step. `preserve_local` keeps the
        // local echoes the snapshot does not know about when the session did not
        // change (a send still in flight); a switch drops them.
        let session_id = self.session_id().unwrap_or_default().to_owned();
        self.settle_local_sends(
            &session_id,
            pending_user_messages
                .iter()
                .map(|message| message.origin_request_id.as_str()),
        );
        self.chat.rebuild_with_pending_queue(
            pending_user_messages.into_iter().map(|message| {
                (
                    message.origin_request_id,
                    UserMessageBody::new(message.content, message.media)
                        .with_sender(message.sender, message.origin_session_id),
                )
            }),
            !switched,
        );
        self.ctx.reset();

        // Session facts (skills / rules counts) ride the snapshot straight into
        // the welcome nameplate's right column — they are *environment* facts,
        // not transcript content. They used to land in the chat as a system
        // message ("loaded 2 skills, 1 rules · /skills for details"), which put
        // a log line under the pixel wordmark on the start screen; the details
        // themselves stay behind /skills so the sync payload carries lists, not
        // rendered blobs.
        //
        // The same snapshot is the session's own metadata, restored *before*
        // the turn state below: the terminal title carries the workdir suffix,
        // and it must already be the new session's label when that title is
        // composed (a session switch with no tick to self-correct on).
        self.session_facts = agent.as_ref().map(|agent_info| SessionFacts {
            skills: agent_info.skills.len(),
            rules: agent_info.rules.len(),
        });
        if let Some(agent_info) = &agent {
            self.status.set_model(crate::ui::status_bar::ModelUpdate {
                id: agent_info.model_id.clone(),
                name: agent_info.model_name.clone(),
                provider: agent_info.provider_name.clone(),
                display_name: agent_info.model_display_name.clone(),
            });
            self.status.workdir = agent_info.workspace.clone();
        } else if switched {
            self.status.workdir = None;
        }

        // 用量基线：快照与快照之后的 live 增量同一条有序 WS 通道——这里的
        // 三个累计器**赋值**（不是累加），此后每个 `llm_call_metrics` 加增量。
        // 这正是「resume 后不再从 0 累起」的落点：快照带什么就是什么（不带 →
        // 零基线，与没有用量同义）。绝不用 HTTP `/api/session/info`
        // 做基线：两个通道无定序，在途事件会被重复计入。
        let usage = usage.unwrap_or_default();
        self.status.session_prompt_tokens = usage.prompt_tokens;
        self.status.session_completion_tokens = usage.completion_tokens;
        self.status.session_cached_tokens = usage.cached_tokens;

        // Ask flows are session-scoped interactive state, not rendered
        // history: without this, a reconnect / session switch while an
        // ask is pending would leave the live-registered flow in the
        // deque AND re-register it from the replayed pending ask —
        // the duplicate stale front entry would later swallow the
        // answer of a subsequent ask (posted to a dead tool_call_id).
        self.clear_ask_state();
        // The model panel targets the previous session (preselect +
        // apply go to its session_id) — a sync means the session
        // changed, so the panel must not survive it.
        self.model_panel = None;

        // Restore working state BEFORE feeding uncommitted content, so
        // the spinner and terminal title reflect an
        // in-progress turn (a mid-turn resume). `turn_started_at`
        // restores the real elapsed instead of recounting from resume.
        //
        // The snapshot states the turn state and we read it: no inference, no
        // fallback. `status` decides in both directions — `working` / `waiting`
        // enter it, `idle` / `inactive` clear a stale one (the view can be
        // replaced under a running turn by a switch / reconnect, and the past
        // turn's `Done` is filtered out as a foreign session's event).
        let turn_instant = turn_started_at
            .as_deref()
            .and_then(turn_state::instant_from_utc_iso);
        if status.turn_in_flight() {
            self.turn.start();
            if let Some(instant) = turn_instant {
                self.turn.started_at = Some(instant);
            }
            let working_title =
                title::title_working(self.turn.spinner.frame_str(), self.dir_label().as_deref());
            self.turn.last_title = Some(working_title.clone());
            self.push_intent(AppIntent::SetTitle(working_title));
        } else if self.turn.working {
            self.finish_turn();
            self.push_intent(AppIntent::SetTitle(title::title_idle(
                self.dir_label().as_deref(),
            )));
        }

        // Replay order: messages → uncommitted → uncommitted_tools →
        // events. This makes diff anchoring structural: the tool_use
        // block that produced a diff is a *finalized* block, so it is
        // built as a ToolCall cell by step 1/2 before step 4 applies
        // the diff — the anchor always exists first.
        //
        // Ask cards land where the `AskUserQuestion` call sat, not at the tail:
        // the message pass records those positions, the event pass consumes them
        // (see `replay::AskAnchors`).
        let mut ask_anchors = replay::AskAnchors::default();
        // 1. Committed Message projections (text/thinking/ToolCall cells).
        replay::replay_messages(&mut self.chat, &messages, &mut ask_anchors);
        // 2. Uncommitted assistant Message projection — SAME replay path
        //    (a single Message payload, not a list). Never fed to
        //    handle_event as a pseudo-event.
        if let Some(uncommitted_msg) = &uncommitted {
            replay::replay_messages(
                &mut self.chat,
                std::slice::from_ref(uncommitted_msg),
                &mut ask_anchors,
            );
        }
        if status.turn_in_flight() {
            for (call_id, timing) in tool_execution_timings {
                self.chat.set_tool_execution_timing(&call_id, timing);
            }
        }
        // 3. Unfinished tool calls' raw args fragments — through the
        //    EXISTING live ToolCallStream branch (client-side partial
        //    parse via partial_json.rs); zero new rendering logic. The
        //    subsequent live tool_call_stream deltas append seamlessly.
        for tool in &uncommitted_tools {
            let tool_call_id = tool
                .get("tool_call_id")
                .and_then(|v| v.as_str())
                .unwrap_or_default();
            if tool_call_id.is_empty() {
                continue;
            }
            let tool_name = tool
                .get("tool_name")
                .and_then(|v| v.as_str())
                .unwrap_or_default();
            let args_fragment = tool
                .get("args_fragment")
                .and_then(|v| v.as_str())
                .unwrap_or_default();
            self.handle_event(WingEvent::ToolCallStream {
                tool_call_id: tool_call_id.to_string(),
                tool_name: tool_name.to_string(),
                args_fragment: args_fragment.to_string(),
                is_final: false,
                // session_id None → bypasses the cross-session filter
                // (this is the session we just switched to).
                meta: EventMeta {
                    created_at: String::new(),
                    session_id: None,
                    request_id: String::new(),
                },
            });
        }
        // 4. Durable fact events (diff anchored onto cells above; ask
        //    rendered as an answerable card). replay_events builds the ask
        //    cells through the same constructor as the live path;
        //    registering them makes a resumed pending ask answerable
        //    through the same channel.
        for panel in replay::replay_events(&mut self.chat, &events, &mut ask_anchors) {
            self.register_ask_panel(panel);
        }

        tracing::info!(
            message_count = messages.len(),
            has_uncommitted = uncommitted.is_some(),
            uncommitted_tools_count = uncommitted_tools.len(),
            event_count = events.len(),
            status = ?status,
            has_draft = draft.is_some(),
            "session replayed"
        );

        // Restore draft to input box if present.
        if let Some(draft_text) = draft {
            self.input.set_text(&draft_text);
        }

        if switched || name.is_some() {
            self.status.session_name = name;
        }

        // Model / provider / workdir came with the snapshot (restored at the
        // top of this function — the title needs the workdir before it is
        // composed).
        self.refresh_copy_candidates();

        // Project the restored view onto the program-status record: a replayed
        // ask queue is what the agent is blocked on, a live turn is `working`,
        // an idle snapshot is `idle`. A session switch or reconnect must not
        // leave the record describing the view that was replaced.
        self.sync_program_status();
        self.offer_uncertain_recovery();
    }

    /// Render a **settled** ask record (live lane) and retire its queued panel.
    ///
    /// The rendering goes through [`crate::ui::chat_view::ChatView::settle_ask`]
    /// — the same entry the resume replay calls — so live and resume cannot
    /// disagree about what a finished ask looks like. What is left here is app
    /// state: a panel still queued for this id (the user never answered: it
    /// expired, or the turn was interrupted) must stop owning the keyboard and
    /// stop claiming the agent is blocked on it.
    fn settle_ask_card(
        &mut self,
        tool_call_id: &str,
        questions: &[crate::protocol::AskQuestion],
        state: crate::protocol::AskEndState,
        answer: Option<&str>,
    ) {
        // `None` = the tail: a live ask is happening now, so its card belongs
        // at the end of the transcript (the replay passes a chain position).
        self.chat
            .settle_ask(tool_call_id, questions, state, answer, None);
        if self.retire_ask_panel(tool_call_id) {
            self.sync_program_status();
        }
    }

    /// Handle tool call results with tool-specific routing.
    ///
    /// Rendering decisions (hidden, full, truncated) are delegated to
    /// `ToolCallBlock::to_lines()` via the `ToolRenderer` strategy pattern.
    pub(super) fn handle_tool_result(
        &mut self,
        tool_name: String,
        tool_args: serde_json::Value,
        tool_call_id: String,
        tool_result: String,
        tool_success: bool,
    ) {
        // `AskUserQuestion` has no tool card (its card is the ask event's), so
        // its result must not resurrect one: the unified path below would
        // append an orphan cell. The ask event already settled the card.
        if !super::draws_tool_card(&tool_name) {
            return;
        }

        // Special handling for TodoWrite — render as TodoMessage cell
        // anchored directly after its ToolCall cell. Concurrent tool
        // execution makes results arrive out of order, so appending would
        // misplace the todo list below unrelated cells.
        if tool_name == TOOL_TODO
            && tool_success
            && let Some(todo) = TodoMessage::from_tool_args(&tool_args)
        {
            let todo_cell = ChatCell::Todo(todo);
            if let Some(idx) = self.chat.tool_call_index(&tool_call_id) {
                // Mark the ToolCall cell Success (mirrors replay behavior;
                // the early return previously left it Pending forever).
                self.chat
                    .set_tool_result_by_index(idx, tool_result, tool_success);
                // Cannot fail — the ToolCall cell was just located above.
                let _ = self.chat.insert_after_tool_call(&tool_call_id, todo_cell);
            } else {
                // Orphan result (lost ToolCall event) — mirror the unified
                // path below: show the ToolCall block, then the todo list.
                let mut block = ToolCallBlock::new(tool_name, tool_args, tool_call_id);
                block.set_result(tool_result, tool_success);
                self.chat.push(ChatCell::ToolCall(block));
                self.chat.push(todo_cell);
            }
            tracing::debug!("todo updated");
            return;
        }

        // Unified path: set result on existing ToolCallBlock, or create orphan.
        if let Some(idx) = self.chat.tool_call_index(&tool_call_id) {
            self.chat
                .set_tool_result_by_index(idx, tool_result, tool_success);
        } else {
            let mut block = ToolCallBlock::new(tool_name, tool_args, tool_call_id);
            block.set_result(tool_result, tool_success);
            self.chat.push(ChatCell::ToolCall(block));
        }
    }
}
