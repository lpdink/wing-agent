//! Slash-command routing lane.
//!
//! One place to read the whole path of a TUI-intercepted command:
//!
//! 1. **Route** — [`COMMANDS`] is the table: name (plus aliases), whether the
//!    command takes an argument tail, and the handler.
//! 2. **Parse** — the handler turns the raw line into an effect: a local
//!    mutation (chat, popup cache, toasts) or an [`AppIntent`] for the runner.
//! 3. **Project the answer** — asynchronous answers (HTTP fetches, session
//!    info, model lists) come back through [`App::handle_fetch_result`], which
//!    lives here as well: "command → request → result" is one path.
//!
//! Only `impl App` methods and the command handlers themselves live in this
//! module; the `App` state stays in the composition root ([`super`]).
//!
//! Call directions: [`super`] (main loop / fetch results) and [`super::modal`]
//! (the composer's submit path, popup refresh) call in; this module calls
//! [`super::modal`] for the `/model` picker.

use super::App;
use super::AppIntent;
use super::FindState;
use super::intent::SendOutcome;
use super::{LocalSend, LocalSendState};
use crate::shared::constants::CLEAR_COMMAND;
use crate::shared::constants::COPY_COMMAND;
use crate::shared::constants::FIND_COMMAND;
use crate::shared::constants::NEW_COMMAND;
use crate::shared::constants::TIPS_COMMAND;
use crate::shared::panels::picker::ModelPanel;
use crate::shared::session_list::{SessionCandidate, session_forest};
use crate::shared::tips::full_text as tips_full_text;
use crate::ui::cells::tool_call::truncate_by_chars;
use crate::ui::chat_view::ChatCell;
use crate::ui::chat_view::FIND_NOTICE_PREFIX;
use crate::ui::chat_view::FindHit;
use crate::ui::chat_view::Submission;
use crate::ui::input_area::ImagePayload;
use crate::ui::input_area::SubmitPayload;
use crate::ui::popup::command::PopupAction;
use crate::ui::status_bar::TurnUsage;
use crate::ui::toast::Toast;
use crate::ui::toast::ToastKind;

/// Classified result of parsing a boolean-style argument.
#[derive(Debug)]
enum BoolArg {
    /// No argument provided (empty string).
    Empty,
    /// `"on"`, `"true"`, or `"1"`.
    On,
    /// `"off"`, `"false"`, or `"0"`.
    Off,
    /// Any other value (already lowercased).
    Other(String),
}

/// Classify a boolean toggle argument.
fn parse_bool_arg(raw: &str) -> BoolArg {
    match raw.to_lowercase().as_str() {
        "on" | "true" | "1" => BoolArg::On,
        "off" | "false" | "0" => BoolArg::Off,
        "" => BoolArg::Empty,
        _ => BoolArg::Other(raw.to_lowercase()),
    }
}

/// Strip `prefix` from `text`, trim, and return `Some` if non-empty.
fn parse_string_arg(text: &str, prefix: &str) -> Option<String> {
    let value = text.strip_prefix(prefix)?.trim().to_string();
    if value.is_empty() { None } else { Some(value) }
}

/// Handler for one table row: the raw input line in, "consumed" out.
type CommandHandler = fn(&mut App, &str) -> bool;

/// The command table row a line routes to, if any.
///
/// The one predicate behind [`App::try_frontend_command`] — callers that only
/// need the *name* (the submit path's dropped-picture notice) ask it instead of
/// re-deriving the match, so "matched" and "named" cannot disagree.
pub(super) fn frontend_command(text: &str) -> Option<&'static CommandRoute> {
    COMMANDS.iter().find(|route| route.matches(text))
}

/// 图片随一次提交被丢掉时的提示文案（命令不是消息，图片没有落点）。
///
/// 两个丢图点必须说同一句话：`submit_message`（命令真的开始跑）与
/// `handle_composer_key` 的 must-select 重写路径（草稿被换回纯文本、提交被拦下
/// 去重开候选 popup）。静默丢一张图是最坏的结果，而文案分叉会让"丢的是哪条命令"
/// 在两个入口上对不上。
pub(super) fn image_dropped_toast(command: &str) -> Toast {
    Toast::info(
        format!("Image dropped: {command} takes no image"),
        std::time::Duration::from_secs(3),
    )
}

/// One row of the TUI command table.
pub(super) struct CommandRoute {
    /// Canonical spelling, leading slash included.
    pub(super) name: &'static str,
    /// Accepted alternative spellings (`/ss` for `/session`).
    pub(super) aliases: &'static [&'static str],
    /// `true` when the command accepts an argument tail: `/x` and `/x <args>`
    /// both route here. With `false` only the bare spelling does, so
    /// `/clear ` (trailing space, no argument) stays a plain message.
    pub(super) takes_args: bool,
    /// The implementation.
    pub(super) handler: CommandHandler,
}

impl CommandRoute {
    /// Whether this row claims `text`.
    pub(super) fn matches(&self, text: &str) -> bool {
        if text == self.name || self.aliases.contains(&text) {
            return true;
        }
        if !self.takes_args {
            return false;
        }
        std::iter::once(self.name)
            .chain(self.aliases.iter().copied())
            .any(|name| text.starts_with(&format!("{name} ")))
    }
}

/// Every line the TUI intercepts before it would reach the model.
///
/// Rows are matched in order; names and aliases are unique (pinned by a test),
/// so no row can shadow another.
pub(super) const COMMANDS: &[CommandRoute] = &[
    // ---- Local (frontend-only) commands ----
    CommandRoute {
        name: CLEAR_COMMAND,
        aliases: &[],
        takes_args: false,
        handler: clear_chat,
    },
    CommandRoute {
        name: NEW_COMMAND,
        aliases: &[],
        takes_args: false,
        handler: new_draft,
    },
    CommandRoute {
        name: TIPS_COMMAND,
        aliases: &[],
        takes_args: false,
        handler: show_tips,
    },
    CommandRoute {
        name: COPY_COMMAND,
        aliases: &[],
        takes_args: true,
        handler: copy_assistant_message,
    },
    CommandRoute {
        name: FIND_COMMAND,
        aliases: &[],
        takes_args: true,
        handler: find_in_transcript,
    },
    CommandRoute {
        name: "/recover",
        aliases: &[],
        takes_args: false,
        handler: recover_submission,
    },
    CommandRoute {
        name: "/sync",
        aliases: &[],
        takes_args: false,
        handler: refresh_session,
    },
    // ---- HTTP-migrated commands (side effect = AppIntent) ----
    CommandRoute {
        name: "/context",
        aliases: &[],
        takes_args: false,
        handler: show_context_info,
    },
    CommandRoute {
        name: "/skills",
        aliases: &[],
        takes_args: false,
        handler: show_skills_info,
    },
    CommandRoute {
        name: "/model",
        aliases: &[],
        takes_args: true,
        handler: open_model_picker,
    },
    CommandRoute {
        name: "/agents",
        aliases: &[],
        takes_args: true,
        handler: use_agent,
    },
    CommandRoute {
        name: "/title",
        aliases: &[],
        takes_args: true,
        handler: set_or_show_title,
    },
    CommandRoute {
        name: "/workdir",
        aliases: &[],
        takes_args: true,
        handler: set_or_show_workdir,
    },
    CommandRoute {
        name: "/think",
        aliases: &[],
        takes_args: true,
        handler: set_thinking,
    },
    CommandRoute {
        name: "/yolo",
        aliases: &[],
        takes_args: true,
        handler: set_yolo,
    },
    CommandRoute {
        name: "/compact",
        aliases: &[],
        takes_args: true,
        handler: compact_session,
    },
    CommandRoute {
        name: "/btw",
        aliases: &[],
        takes_args: true,
        handler: ask_aside,
    },
    CommandRoute {
        name: "/reload",
        aliases: &[],
        takes_args: false,
        handler: reload_system,
    },
    CommandRoute {
        name: "/fork",
        aliases: &[],
        takes_args: true,
        handler: fork_session,
    },
    CommandRoute {
        name: "/rewind",
        aliases: &[],
        takes_args: true,
        handler: rewind_session,
    },
    CommandRoute {
        name: "/session",
        aliases: &["/ss"],
        takes_args: true,
        handler: resume_session,
    },
    // ---- 设置面板（TUI 写配置的唯一入口） ----
    CommandRoute {
        name: "/settings",
        aliases: &["/config", "/set"],
        takes_args: false,
        handler: open_settings_command,
    },
];

impl App {
    /// Submit the composer's product: try the command table, else send as
    /// message.
    ///
    /// The payload travels whole, and the two halves part ways here: a
    /// frontend command reads the text and **never touches the pictures** — a
    /// command runs locally, it is not a message, so there is nowhere for a
    /// picture to ride. A paste chip's payload survives that path (its text
    /// form is already inside `text`), a picture's does not, so the drop is
    /// announced (see below).
    ///
    /// Returns `true` if it was consumed (either as a command or message).
    pub(super) fn submit_message(&mut self, payload: SubmitPayload) -> bool {
        // 同一个谓词：`Some` ⟺ `try_frontend_command` 命中（下面那句提示读它取命令名）。
        let command = frontend_command(&payload.text).map(|route| route.name);
        if self.try_frontend_command(&payload.text) {
            if let Some(command) = command
                && !payload.images.is_empty()
            {
                // 命令不是消息，图片没有落点。罕见，但静默丢一张图是最坏的结果，
                // 所以这里说一句（命令自己的 toast 若也有，会被它顶掉——命令的效果
                // 在屏幕上看得见，而图片的消失看不见）。
                self.show_toast(image_dropped_toast(command));
            }
            return true;
        }
        let images: Vec<_> = payload
            .images
            .into_iter()
            .map(ImagePayload::into_image)
            .collect();
        if self.pending_session_snapshot.is_some() {
            self.restore_draft(Submission::new(payload.text, images));
            self.show_snapshot_wait();
            return true;
        }

        // 手动压缩在飞：这一条不发出去——后端也会把它留在 inbox 里直到压缩收口，
        // 但用户此刻最需要的是"知道为什么没发出去"，而不是一条悬着的 pending 气泡。
        // 草稿已经被 composer 清空，这里把整份提交产物（正文 + 图片 chip）原样还回去。
        if self.compacting {
            self.restore_draft(Submission::new(payload.text, images));
            // 持久提示：压缩可能还有几十秒，这条同时是"为什么发不出去"的解释。
            self.show_toast(Toast::persistent(
                format!("{COMPACT_TOAST_PREFIX} — message kept in the draft"),
                ToastKind::Warning,
            ));
            return true;
        }
        let request_id = crate::protocol::generate_request_id();
        // 提交产物随 pending 条目一起留下（正文 + 图片 + 预测引用）：气泡用它拼内容
        // （图块 / 标签），失败回填用它把原件还给草稿。图片字节因此多存一份（≤1 MiB/张），
        // 换来「被拒 / 失败之后内容还在用户手里」。
        let submission = Submission::new(payload.text.clone(), images.clone());
        // 本机就有字节：pending 气泡立刻能画（不必等上传往返，也不必再抓一次）。引用是
        // 按内容寻址预测的（`Submission::media`，与上传回执同 id）；这里把字节**再拷一份**
        // 进图片 lane 的缓存（提交产物那份随 pending 条目走，lane 这份随图片被淘汰）。
        for (image, picture) in submission.images.iter().zip(submission.media()) {
            self.images
                .supply_media(&picture.id, std::sync::Arc::new(image.bytes.clone()));
        }
        self.chat.push_pending(request_id.clone(), submission);
        self.push_intent(AppIntent::SendMessage {
            content: payload.text,
            tool_call_id: None,
            request_id,
            // 上传只要图片本身（标签是纯展示）。
            images,
        });
        self.turn.usage = TurnUsage::default();
        true
    }

    pub(super) fn track_local_send(&mut self, session_id: &str, request_id: &str) {
        if let Some(submission) = self.chat.pending_submission(request_id) {
            self.local_sends.push(LocalSend {
                session_id: session_id.to_owned(),
                request_id: request_id.to_owned(),
                epoch: self.draft_recovery_epoch,
                submission,
                state: LocalSendState::Writing { stream_lost: false },
            });
        }
    }

    pub(super) fn mark_send_stream_lost(&mut self, session_id: Option<&str>) {
        for sent in &mut self.local_sends {
            if session_id.is_none_or(|id| id == sent.session_id) {
                sent.state = match sent.state {
                    LocalSendState::Writing { .. } => LocalSendState::Writing { stream_lost: true },
                    LocalSendState::AwaitingAcceptance | LocalSendState::Uncertain => {
                        LocalSendState::Uncertain
                    }
                };
            }
        }
    }

    pub(super) fn take_local_send(
        &mut self,
        session_id: &str,
        request_id: &str,
    ) -> Option<LocalSend> {
        let index = self
            .local_sends
            .iter()
            .position(|sent| sent.session_id == session_id && sent.request_id == request_id)?;
        Some(self.local_sends.remove(index))
    }

    pub(super) fn settle_local_sends<'a>(
        &mut self,
        session_id: &str,
        request_ids: impl IntoIterator<Item = &'a str>,
    ) {
        for id in request_ids {
            self.confirm_first_send(session_id, id);
            self.take_local_send(session_id, id);
        }
    }

    fn finish_local_send(&mut self, session_id: &str, request_id: String, outcome: SendOutcome) {
        if let SendOutcome::Unsent(reason) = outcome {
            let fallback = self
                .take_local_send(session_id, &request_id)
                .filter(|sent| sent.epoch == self.draft_recovery_epoch)
                .map(|sent| sent.submission);
            self.restore_failed_send(session_id, &request_id, &reason, fallback);
            return;
        }
        if matches!(outcome, SendOutcome::Written)
            && self.confirm_first_send(session_id, &request_id)
        {
            self.take_local_send(session_id, &request_id);
            return;
        }
        let Some(sent) = self
            .local_sends
            .iter_mut()
            .find(|sent| sent.session_id == session_id && sent.request_id == request_id)
        else {
            // A precise gateway event may precede the socket receipt.
            return;
        };
        let reason = match outcome {
            SendOutcome::Written
                if matches!(sent.state, LocalSendState::Writing { stream_lost: false }) =>
            {
                sent.state = LocalSendState::AwaitingAcceptance;
                return;
            }
            SendOutcome::Written => "connection lost before gateway confirmation".into(),
            SendOutcome::Uncertain(reason) => reason,
            SendOutcome::Unsent(_) => unreachable!(),
        };
        sent.state = LocalSendState::Uncertain;
        if self.session_id() == Some(session_id) {
            self.chat.remove_pending(std::slice::from_ref(&request_id));
        }
        if self.subscription_target() == Some(session_id) {
            let action = if self.has_unconfirmed_first_send(session_id) {
                "retry the first message"
            } else {
                "restore the draft"
            };
            self.show_toast(Toast::warning(
                format!("Message delivery unknown: {reason}. Use /recover to {action}."),
                std::time::Duration::from_secs(8),
            ));
        }
    }

    pub(super) fn offer_uncertain_recovery(&mut self) {
        if self.local_sends.iter().any(|sent| {
            Some(sent.session_id.as_str()) == self.session_id()
                && sent.state == LocalSendState::Uncertain
        }) {
            let action = if self
                .session_id()
                .is_some_and(|id| self.has_unconfirmed_first_send(id))
            {
                "retry the first message"
            } else {
                "restore its draft"
            };
            self.show_toast(Toast::warning(
                format!("A submission has uncertain delivery. Use /recover to {action}."),
                std::time::Duration::from_secs(8),
            ));
        }
    }

    /// Restore a failed local send, including after a same-session replay.
    pub(super) fn restore_failed_send(
        &mut self,
        session_id: &str,
        request_id: &str,
        reason: &str,
        fallback: Option<std::sync::Arc<Submission>>,
    ) -> bool {
        let pending = self.chat.take_pending(request_id);
        let submission = if self.subscription_target() == Some(session_id) {
            pending.or_else(|| fallback.map(std::sync::Arc::unwrap_or_clone))
        } else {
            None
        };
        let Some(submission) = submission else {
            self.show_toast(Toast::warning(
                reason.to_string(),
                std::time::Duration::from_secs(3),
            ));
            return false;
        };
        self.restore_draft(submission);
        self.show_toast(Toast::warning(
            format!("{reason}; draft restored"),
            std::time::Duration::from_secs(3),
        ));
        true
    }

    /// 手动压缩收口：解除"压缩在飞"并抹掉**自己那条**持久提示（幂等）。
    ///
    /// 会话身份变化（恢复成新会话 / 断线重连 / 新建）也走这里——此时在飞的回执
    /// 已不可信，本地标记必须视为过期，否则发送被永久拦在草稿里。
    ///
    /// 只清 `COMPACT_TOAST_PREFIX` 开头的那条：持久 toast 不止压缩一条，断线时挂的
    /// 「Connection lost — reconnecting…」同样是持久的，顺手抹掉会让断着线的用户
    /// 看不到任何提示（它只在断线那一刻挂一次，不会自己回来）。
    pub(super) fn finish_compaction(&mut self) {
        self.compacting = false;
        if self.toast.as_ref().is_some_and(|toast| {
            toast.persistent && toast.message.starts_with(COMPACT_TOAST_PREFIX)
        }) {
            self.clear_toast();
        }
    }

    /// 把一份提交产物放回草稿：文本 + 图片 chip。
    ///
    /// 空草稿走 `set_text`（提交时的原文精确还原）；草稿里已经有内容（消息在飞的那几
    /// 秒里用户又打了字 / 粘了图）时**追加在末尾**——`set_text` 的既定语义是替换整份
    /// 草稿、连同它的 chip 一起丢，那会吃掉用户刚写的东西。
    pub(super) fn restore_draft(&mut self, submission: Submission) {
        if self.input.is_empty() {
            self.input.set_text(&submission.content);
        } else {
            self.input.move_draft_end();
            if !submission.content.is_empty() {
                self.input.insert_str(&format!("\n{}", submission.content));
            }
        }
        for image in submission.images {
            self.input.insert_image(image);
        }
    }

    /// Route `text` through the command table.
    ///
    /// Returns `true` if the command was recognized and handled locally;
    /// `false` if it should be sent to the gateway as usual.
    pub(super) fn try_frontend_command(&mut self, text: &str) -> bool {
        let Some(route) = frontend_command(text) else {
            return false;
        };
        (route.handler)(self, text)
    }

    /// Update popup state based on current input text.
    ///
    /// Skips requests while the agent is streaming to avoid interference.
    /// HTTP calls are idempotent — no dedup needed.
    ///
    /// 响应路径（fetch 结果、快照）走这里：只原地换行，不产生新请求。
    pub(super) fn update_popup(&mut self) {
        self.update_popup_inner(false);
    }

    /// 输入路径的 popup 更新（按键 / 粘贴改变了 draft）：额外承担
    /// **「面板打开即刷新一次」**（#147）。
    ///
    /// 面板是快照：缓存只负责"先渲染旧行"，不再是"有缓存就不取数"的判据。
    /// 边沿只在输入路径判定（`was_session_panel → is_session_panel`），刷新
    /// 响应走响应路径原地换行——**一次打开恰好一次请求**；流式（agent 忙）
    /// 时沿用既有守卫，不发请求。
    pub(super) fn update_popup_from_input(&mut self) {
        self.update_popup_inner(true);
    }

    fn update_popup_inner(&mut self, from_input: bool) {
        // The modal model panel owns keyboard input — no popup while open.
        if self.model_panel.is_some() {
            return;
        }

        // Streaming guard: defer *refreshes* while the agent is busy.
        // 面板身份必须在更新**之前**读：进入（上一次不在面板里）才是边沿。
        let was_session_panel = self.popup.active.session_panel_command().is_some();
        let text = self.input.text().to_string();
        // 订阅的失败状态投影进缓存：等待首帧的会话占位据此给「加载中 / 更新失败」。
        self.popup.cache.sessions_sync_failed = self.session_sidebar.watch_failing();
        self.popup.cache.sessions_offline = !self.connected;
        // 打开面板：行集来自订阅，先填缓存让首帧就有行——不发任何请求。
        // 「还没有行集」也触发（不限开面板边沿）：占位本身算面板身份，`/rename` 等回执
        // 会在订阅仍 Live 时失效行集，靠下一次按键把行集补回（自愈），不必关掉重开。
        if from_input
            && (!was_session_panel || !self.popup.cache.sessions_fetched)
            && self.popup.cache.sessions.is_empty()
        {
            self.apply_watched_session_picker();
        }
        if let Some(action) = self
            .popup
            .update_from_input(&text, self.view.session_id().unwrap_or_default())
        {
            // 流式守卫**不拦**这一支：`update_from_input` 只在候选缺失时返回
            // action，所以这条 fetch 就是**面板的首帧**（等待态画不画得出东西
            // 因命令而异——`/fork` / `/agents` 会显示一条命令占位行——所以判据
            // 不能看画没画出来，只能看是不是首帧）。丢掉它面板永远停在占位上：
            // 没有任何路径在 turn 结束时补发（响应路径挂在 fetch 结果上，不挂在
            // turn 状态上）。它也不打扰正在跑的一轮：intent 是 spawn 出去的只读
            // GET；"打开即刷新"的请求另有下文的 `!streaming` 守卫。
            match action {
                PopupAction::FetchBranches => {
                    self.push_intent(AppIntent::FetchBranches);
                }
                PopupAction::FetchAgents => {
                    self.push_intent(AppIntent::FetchAgents);
                }
            }
            return;
        }
        // 刚打开面板、或面板还没有行集（且这次是输入路径）→ 用列表订阅的行集填一次
        // （同步，不发请求）。后者覆盖「订阅仍 Live 但行集被失效」的按键自愈。
        if from_input
            && (!was_session_panel || !self.popup.cache.sessions_fetched)
            && self.popup.active.session_panel_command().is_some()
        {
            self.apply_watched_session_picker();
        }
    }

    /// Refresh `/copy` candidate cache from current chat state.
    pub(super) fn refresh_copy_candidates(&mut self) {
        self.popup.cache.copies = self.chat.collect_assistant_messages();
    }

    /// Invalidate the picker candidates and schedule a refresh for the visible sidebar.
    ///
    /// Called after session-mutating operations (resume, create, fork, title
    /// update) succeed, ensuring the popup always shows fresh data. 复位的是
    /// "抓过没有"而不是"有没有内容"：空列表也是抓过的结果，切换会话后必须
    /// 重新抓（见 `CandidateCache::sessions_fetched`）。
    pub(super) fn invalidate_session_cache(&mut self) {
        self.popup.cache.invalidate_sessions();
    }

    pub(super) fn apply_popup_sessions(&mut self, candidates: &[SessionCandidate]) {
        let anchor = self.popup.active.selected_name().map(str::to_owned);
        self.popup
            .level_view
            .retain_existing(|id| candidates.iter().any(|row| row.id == id));
        self.popup.cache.sessions = session_forest(candidates)
            .tree()
            .iter()
            .map(|entry| candidates[entry.index].clone())
            .collect();
        self.popup.cache.sessions_fetched = true;
        self.update_popup();
        if let Some(anchor) = anchor {
            self.popup.active.reselect(&anchor);
        }
    }

    /// Apply a background fetch result to app state.
    ///
    /// Called from the main event loop when a spawned fetch task completes.
    /// Session-scoped results use the active session guard. The shared session
    /// list tracks its picker waiter independently from the sidebar snapshot.
    pub(super) fn handle_fetch_result(&mut self, result: crate::app::intent::FetchResult) {
        use crate::app::intent::{FetchPayload, GatewayDirectory};

        let crate::app::intent::FetchResult {
            session_id,
            payload,
        } = result;

        // 粘贴图片的压缩回执属于 **composer**，不属于会话：草稿跨会话还在，而守卫一旦
        // 丢掉它，流水线的「在飞」标记就永远为真（之后所有粘贴都不落地）。所以它在
        // 守卫**之前**分派。
        if let FetchPayload::ClipboardImage { target, result } = payload {
            self.on_clipboard_compressed(target, result);
            return;
        }

        if let FetchPayload::SendFinished {
            request_id,
            outcome,
        } = payload
        {
            self.finish_local_send(&session_id, request_id, outcome);
            return;
        }

        // 本地剪贴板读取（L1）的回执同样是 composer 的：换过会话草稿还在，粘贴照落
        // （文本进草稿、图片进流水线）。
        if let FetchPayload::ClipboardPaste(result) = payload {
            self.on_clipboard_paste(result);
            return;
        }

        // 媒体图的字节回执也在守卫**之前**：字节是内容寻址的（id 就是内容），与会话无关，
        // 而 lane 的「在飞」只在 `supply` / `fail` 里按 id 撤销——守卫丢掉它，这几张图就会
        // 被永久跳过（切回原会话也只有 caption）。同 `ClipboardImage` 的先例。
        if let FetchPayload::MediaBytes { media_id, result } = payload {
            match result {
                Ok(bytes) => self.images.supply_media(&media_id, bytes),
                Err(_) => self.images.media_failed(&media_id),
            }
            return;
        }

        // 压缩回执也在守卫**之前**：它清的是"压缩在飞"这个本地标记，不给它一条
        // 生路，用户之后每条消息都只能留在草稿里（`/compact` 也会一直被拒）。
        // toast 只在同一个会话里说——否则那句话描述的是别的会话的上下文。
        if let FetchPayload::CompactFailed { message } = payload {
            self.finish_compaction();
            if session_id == self.session_id().unwrap_or_default() {
                self.show_toast(Toast::error(message, std::time::Duration::from_secs(3)));
            }
            return;
        }
        if let FetchPayload::CompactDone {
            original,
            compressed,
        } = payload
        {
            self.finish_compaction();
            if session_id == self.session_id().unwrap_or_default() {
                self.show_toast(Toast::info(
                    format!("Compact done: {original} → {compressed} tokens"),
                    std::time::Duration::from_secs(3),
                ));
            }
            return;
        }

        // 旁路的回执同样在会话守卫**之前**、按 `request_id` 认领：卡片自己带认领键，
        // 关掉卡片 / 换了会话就是"认领不到 → 丢弃"（关卡片只隐藏，请求继续跑）。
        if let FetchPayload::AsideDone {
            request_id,
            response,
        } = payload
        {
            if !self.aside_done_receipt(&request_id, &response) {
                // 卡片已关 / 已切会话 / 被快照换掉：结果无处可落，但不能零痕迹。
                tracing::debug!(
                    %request_id,
                    "discarding an aside result whose card is gone"
                );
            }
            return;
        }
        if let FetchPayload::AsideFailed {
            request_id,
            message,
        } = payload
        {
            if !self.aside_failed_receipt(&request_id, &message) {
                tracing::debug!(
                    %request_id,
                    "discarding an aside failure whose card is gone"
                );
            }
            return;
        }

        if let FetchPayload::SessionListWatch { generation, result } = payload {
            self.session_sidebar.finish_watch(generation, result);
            // 面板开着就跟着推送走：订阅是唯一的活动行集来源。
            if self.popup.active.session_panel_command().is_some() {
                // 订阅活着就填行；还没行集时失败也要刷新占位的同步状态
                // （加载中 → 更新失败），否则面板停在旧占位上，失败仍不可见。
                if !self.apply_watched_session_picker() {
                    self.refresh_waiting_session_placeholder();
                }
            }
            return;
        }

        // Session guard: discard results from a previous session.
        if !matches!(payload, FetchPayload::Directory { .. })
            && session_id != self.session_id().unwrap_or_default()
        {
            tracing::debug!(
                stale = %session_id,
                current = ?self.session_id(),
                "discarding stale fetch result"
            );
            return;
        }

        match payload {
            FetchPayload::Info(info) => {
                // The model identity group travels whole: `model_id` is the
                // reference word, `model` the call name, `provider_name` the
                // runtime fact (info ships it now — no more "clear the provider
                // when the model changes" guesswork). The display label falls
                // back to the local `/api/models` snapshot only when the
                // gateway did not ship one, so a reconnect does not drop a
                // label that is already known: by id when there is one, by
                // call name for id-less sessions (display only).
                let model_display_name = info.model_display_name.clone().or_else(|| {
                    match info.model_id.as_deref().filter(|id| !id.trim().is_empty()) {
                        Some(id) => self.model_display_label(id),
                        None => self.model_display_label_by_name(&info.model),
                    }
                });
                self.status.set_model(crate::ui::status_bar::ModelUpdate {
                    id: info.model_id.clone(),
                    name: info.model.clone(),
                    provider: info.provider_name.clone(),
                    display_name: model_display_name,
                });
                self.status.agent = info.template_name;
                self.status.total_tokens = info.total_tokens;
                self.status.context_window_tokens = info.context_window_tokens;
                self.status.thinking = info.thinking;
                self.status.reasoning_effort = info.reasoning_effort;
                self.status.yolo = info.yolo;
                self.status.session_name = info.session_name;
                self.status.workdir = info.workdir;
                // pin 星标的唯一数据来源（快照不带标签，见 `apply_sync_session`
                // 的补取）——以服务端读回的 `pin` 标签为准。
                self.status.pinned = crate::shared::pinning::is_pinned(&info.tags);
                self.refresh_title();
                tracing::info!(model = %self.status.model, model_id = ?self.status.model_id, "session info received");
            }
            FetchPayload::Directory {
                directory: GatewayDirectory::Commands(resp),
                ..
            } => {
                self.popup.cache.commands = resp.commands;
                self.update_popup();
            }
            FetchPayload::Directory {
                directory: GatewayDirectory::Models(resp),
                ..
            } => {
                if resp.providers.is_empty() {
                    // Nothing to choose from — tell the user, keep any open
                    // panel as it was.
                    self.show_toast(Toast::warning(
                        "No models available",
                        std::time::Duration::from_secs(3),
                    ));
                } else {
                    self.model_sources = resp.providers;
                    if let Some(panel) = self.model_panel.as_mut() {
                        // Panel already open: refresh in place, keeping the
                        // current page and cursor, and mirror it into its cell.
                        panel.set_sources(self.model_sources.clone());
                        self.sync_model_panel_cell();
                    } else if self.model_panel_pending {
                        // The user typed `/model` before the cache was
                        // available — deliver the panel now that the fetch
                        // completed.  Clear the flag so a subsequent fetch
                        // (refresh) does NOT reopen after the user closes it.
                        self.model_panel_pending = false;
                        let panel =
                            ModelPanel::new(self.model_sources.clone(), self.current_model_id());
                        self.present_model_panel(panel);
                    }
                    // If the panel was closed (Esc) while the fetch was in
                    // flight, do NOT reopen it — the user's explicit action
                    // takes priority over the stale fetch result.
                }
            }
            FetchPayload::Branches(resp) => {
                self.popup.cache.branches = resp
                    .targets
                    .into_iter()
                    .map(|t| {
                        let preview = truncate_by_chars(&t.content, 80);
                        (t.uuid, preview)
                    })
                    .collect();
                self.update_popup();
            }
            FetchPayload::Directory {
                directory: GatewayDirectory::Agents(resp),
                ..
            } => {
                self.popup.cache.agents = resp
                    .agents
                    .into_iter()
                    .map(|a| (a, String::new()))
                    .collect();
                self.update_popup();
            }
            FetchPayload::ContextInfo(text) => {
                self.chat.push(ChatCell::SystemMessage(text));
            }
            FetchPayload::SkillsInfo(text) => {
                self.chat.push(ChatCell::SystemMessage(text));
            }
            FetchPayload::Toast { message, is_error } => {
                if is_error {
                    self.show_toast(Toast::error(message, std::time::Duration::from_secs(3)));
                } else {
                    self.show_toast(Toast::info(message, std::time::Duration::from_secs(3)));
                }
            }
            FetchPayload::Settings { schema, state } => {
                self.handle_settings_fetch(*schema, *state);
            }
            FetchPayload::SettingsSaved(response) => {
                self.settle_gateway_save(crate::app::settings::GatewaySaveReport::Saved(*response));
            }
            FetchPayload::SettingsSaveError { message, conflict } => {
                self.settle_gateway_save(crate::app::settings::GatewaySaveReport::Failed {
                    message,
                    conflict,
                });
            }
            // 上面已经分派过（这些回执不属于会话：composer 的压缩 / 本地读取 / pending 的
            // 发送失败 / 内容寻址的媒体字节 / 压缩收口 / 旁路）。
            FetchPayload::Draft(_)
            | FetchPayload::ClipboardImage { .. }
            | FetchPayload::ClipboardPaste(_)
            | FetchPayload::SendFinished { .. }
            | FetchPayload::CompactDone { .. }
            | FetchPayload::CompactFailed { .. }
            | FetchPayload::MediaBytes { .. }
            | FetchPayload::SessionListWatch { .. }
            | FetchPayload::AsideDone { .. }
            | FetchPayload::AsideFailed { .. } => {}
        }
    }
}

// ---------------------------------------------------------------------------
// Handlers — local commands
// ---------------------------------------------------------------------------

/// `/clear` — wipe the chat view (history stays on the gateway).
fn clear_chat(app: &mut App, _text: &str) -> bool {
    app.draft_recovery_epoch = app.draft_recovery_epoch.wrapping_add(1);
    app.chat.clear();
    // 旁路卡片是这条视图的一部分：清视图就清掉它（不持久化的同一代价）。
    app.clear_aside();
    app.refresh_copy_candidates();
    app.show_toast(Toast::info(
        "Chat cleared",
        std::time::Duration::from_secs(2),
    ));
    true
}

/// `/recover` retries an ambiguous first HTTP send or restores an uncertain WebSocket submission.
fn recover_submission(app: &mut App, _text: &str) -> bool {
    if app
        .session_id()
        .is_some_and(|id| app.has_unconfirmed_first_send(id))
    {
        app.push_intent(AppIntent::RetryFirstSend);
        return true;
    }
    if app.subscription_target() == app.session_id()
        && let Some(index) = app.local_sends.iter().rposition(|sent| {
            Some(sent.session_id.as_str()) == app.session_id()
                && sent.state == LocalSendState::Uncertain
        })
    {
        let sent = app.local_sends.remove(index);
        app.chat
            .remove_pending(std::slice::from_ref(&sent.request_id));
        app.restore_draft(std::sync::Arc::unwrap_or_clone(sent.submission));
        app.show_toast(Toast::warning(
            "Draft restored. Delivery was uncertain. Check the conversation before sending again.",
            std::time::Duration::from_secs(6),
        ));
    } else {
        app.show_toast(Toast::info(
            "No uncertain submission to recover for this session",
            std::time::Duration::from_secs(3),
        ));
    }
    true
}

fn refresh_session(app: &mut App, _text: &str) -> bool {
    app.push_intent(AppIntent::RefreshSession);
    true
}

/// `/tips` — list every startup tip in the chat.
///
/// 欢迎屏只轮换显示一条；想看全量就这条命令 —— 两个出口读的是同一个池子。
fn show_tips(app: &mut App, _text: &str) -> bool {
    app.chat.push(ChatCell::SystemMessage(tips_full_text()));
    true
}

/// `/new` — open a draft in the launch workspace.
fn new_draft(app: &mut App, _text: &str) -> bool {
    app.push_intent(AppIntent::NewDraft);
    true
}

/// `/copy [N]` — copy the N-th (or last) assistant message to clipboard.
fn copy_assistant_message(app: &mut App, text: &str) -> bool {
    use std::time::Duration;

    let index = text
        .strip_prefix("/copy ")
        .and_then(|s| s.trim().parse::<usize>().ok());

    let content = match index {
        Some(n) => app.chat.nth_assistant_text(n).map(String::from),
        None => app.chat.last_assistant_text().map(String::from),
    };

    let Some(content) = content else {
        app.show_toast(Toast::warning(
            "No assistant message to copy",
            Duration::from_secs(2),
        ));
        return true;
    };

    app.push_intent(AppIntent::CopyToClipboard(content));
    true
}

// ---------------------------------------------------------------------------
// Handlers — local transcript search
// ---------------------------------------------------------------------------

/// `/find [text]` — 在当前会话已加载的 transcript 里找子串，跳到命中那条消息。
///
/// `/find <text>` 换一次搜索（落点是**最新**的一条命中）；无参数的 `/find` 沿上一次的
/// needle 往上一条跳、到顶回绕到最新。纯前端命令：不读写网关，只动 `app.chat` 的滚动
/// 位置和 `/find` 自己的通知格。
///
/// 步骤顺序是契约：**先**写 / 改写通知，**最后**才 `scroll_to` —— `push` 不动
/// `scroll_offset`，而 `scroll_to` 会重设 `auto_scroll`，跳转放最后才不会被通知
/// 的插入破坏落点。
fn find_in_transcript(app: &mut App, text: &str) -> bool {
    const TOAST: std::time::Duration = std::time::Duration::from_secs(2);

    let arg = text.strip_prefix(FIND_COMMAND).unwrap_or_default().trim();
    if !arg.is_empty() {
        // 新 needle：锚清零（下次从最新一条开始）。
        app.find = Some(FindState {
            needle: arg.to_string(),
            last_cell: None,
            epoch: app.chat.structure_epoch(),
        });
    }
    let Some(state) = app.find.as_ref() else {
        app.show_toast(Toast::warning("Usage: /find <text>", TOAST));
        return true;
    };
    let (needle, last_cell, epoch) = (state.needle.clone(), state.last_cell, state.epoch);

    // 整份 transcript 重建过（`clear()` 会 bump epoch：切会话 / re-sync / rewind /
    // compaction / `/clear`）→ 通知格和锚都已失效（通知是本地 cell，不进 history）。
    if epoch != app.chat.structure_epoch() {
        app.find = None;
        app.show_toast(Toast::warning(
            "Transcript reloaded — run /find again",
            TOAST,
        ));
        return true;
    }

    // 落点永远取自**本次**刚算出来的 hits（见 [`FindState`]）：跨调用的下标会漂。
    let (cell_index, notice_text) = {
        let hits = app.chat.find_hits(&needle);
        if hits.is_empty() {
            app.show_toast(Toast::warning(format!("No match for \"{needle}\""), TOAST));
            return true;
        }
        let at = next_hit(&hits, last_cell);
        let hit = &hits[at];
        let notice = format!(
            "{FIND_NOTICE_PREFIX}{}/{} · #{} {} · {}",
            at + 1,
            hits.len(),
            hit.cell_index + 1,
            hit.kind,
            hit.snippet,
        );
        (hit.cell_index, notice)
    };

    // 通知先落地：原地改写上一次的那一格（不追加，否则长会话会被搜索结果刷屏），
    // 没有就追加一条新的。**turn 在跑时不写** —— `append_to_last_assistant` /
    // `append_to_last_thinking` 只在「最后一格就是同类 cell」时续写，尾部多一格
    // SystemMessage 会把正在流式的回复撕成两格（markdown 从半句处重新起块），`push`
    // 的 ReAct 分隔线判据也会被这格打断；这一支只发 toast。
    if !app.turn.working {
        let replaced = app.chat.find_notice_index().is_some_and(|index| {
            app.chat
                .replace_cell(index, ChatCell::SystemMessage(notice_text.clone()))
        });
        if !replaced {
            app.chat.push(ChatCell::SystemMessage(notice_text.clone()));
        }
    }

    // 跳到那一格的顶部行。高度表是**上一帧**量到的：首帧之前、或刚追加还没渲染的
    // 格给 `None`；视口被压成 0 行时也不猜 —— 两处都不滚动、也**不推进锚**（再敲
    // 一次 `/find` 还是这一条命中）。
    let viewport_h = app.geometry.chat_height();
    let Some(top) = app
        .chat
        .cell_top_line(cell_index)
        .filter(|_| viewport_h > 0)
    else {
        app.show_toast(Toast::warning(
            "Find: transcript not laid out yet — /find again",
            TOAST,
        ));
        return true;
    };
    app.chat.scroll_to(top, viewport_h);
    if let Some(state) = app.find.as_mut() {
        state.last_cell = Some(cell_index);
    }
    // 通知格在 transcript 末尾 —— 跳到老命中时它在屏幕外（turn 里更是一格都不写）。
    // 同一条文案再走一个 toast：除了滚动本身，「第几条 / 共几条 + 片段」得当场看得见。
    app.show_toast(Toast::info(notice_text, std::time::Duration::from_secs(3)));
    true
}

/// 升序 `hits` 里「从 `last_cell` 往上一条」那一项的下标。`hits` 必须非空。
///
/// - 还没跳过一次（`None`）→ 最新的一条（`hits.last()`）；
/// - 锚还在命中表里（`p`）→ `p == 0` 回绕到最新，否则上一条 `hits[p - 1]`；
/// - 锚漂移了（那一格被删 / 被中段插入顶走 / 内容变了）→ 取锚之前最靠后的那条命中；
///   锚比所有命中都老 → 回绕到最新。
fn next_hit(hits: &[FindHit<'_>], last_cell: Option<usize>) -> usize {
    let Some(last_cell) = last_cell else {
        return hits.len() - 1;
    };
    if let Some(p) = hits.iter().position(|hit| hit.cell_index == last_cell) {
        if p == 0 { hits.len() - 1 } else { p - 1 }
    } else {
        hits.iter()
            .rposition(|hit| hit.cell_index < last_cell)
            .unwrap_or(hits.len() - 1)
    }
}

// ---------------------------------------------------------------------------
// Handlers — HTTP-migrated commands
// ---------------------------------------------------------------------------

/// `/context` — show the context window usage.
fn show_context_info(app: &mut App, _text: &str) -> bool {
    app.push_intent(AppIntent::ShowContextInfo);
    true
}

/// `/skills` — show loaded skills / rules.
fn show_skills_info(app: &mut App, _text: &str) -> bool {
    app.push_intent(AppIntent::ShowSkillsInfo);
    true
}

/// `/model [ignored]` — open the picker panel.
///
/// Args are ignored (BREAKING): model selection goes through the panel so the
/// applied value is the model id the gateway takes.
fn open_model_picker(app: &mut App, _text: &str) -> bool {
    app.open_model_panel();
    true
}

/// `/agents [name]` — switch agent template, or list the available ones.
fn use_agent(app: &mut App, text: &str) -> bool {
    match parse_string_arg(text, "/agents") {
        Some(agent) => {
            app.push_intent(AppIntent::set_agent(agent));
        }
        None => {
            app.push_intent(AppIntent::FetchAgents);
        }
    }
    true
}

/// `/title [name]` — set the session title, or show the current one.
fn set_or_show_title(app: &mut App, text: &str) -> bool {
    let args = text.strip_prefix("/title").unwrap().trim();
    if args.is_empty() {
        let title = app.status.session_name.as_deref().unwrap_or("(not set)");
        app.show_toast(Toast::info(
            format!("title: {title}"),
            std::time::Duration::from_secs(3),
        ));
    } else {
        app.push_intent(AppIntent::set_title(args.to_string()));
    }
    true
}

/// `/workdir [path]` — set the session workspace, or show the current one.
fn set_or_show_workdir(app: &mut App, text: &str) -> bool {
    let args = text.strip_prefix("/workdir").unwrap().trim();
    if args.is_empty() {
        let wd = app.status.workdir.as_deref().unwrap_or("(not set)");
        app.show_toast(Toast::info(
            format!("workdir: {wd}"),
            std::time::Duration::from_secs(3),
        ));
    } else {
        app.push_intent(AppIntent::set_workdir(args.to_string()));
    }
    true
}

/// `/think [on|off|<effort>]` — toggle reasoning, or show its state.
fn set_thinking(app: &mut App, text: &str) -> bool {
    let args = text.strip_prefix("/think").unwrap().trim();
    match parse_bool_arg(args) {
        BoolArg::Empty => {
            let effort = app.status.reasoning_effort.as_deref().unwrap_or("default");
            let msg = format!("think: {} (effort: {})", app.status.thinking, effort);
            app.show_toast(Toast::info(&msg, std::time::Duration::from_secs(3)));
            true
        }
        BoolArg::On => {
            app.push_intent(AppIntent::set_thinking(true, None));
            true
        }
        BoolArg::Off => {
            app.push_intent(AppIntent::set_thinking(false, None));
            true
        }
        BoolArg::Other(effort)
            if matches!(effort.as_str(), "low" | "medium" | "high" | "xhigh" | "max") =>
        {
            app.push_intent(AppIntent::set_thinking(true, Some(effort)));
            true
        }
        BoolArg::Other(_) => {
            app.show_toast(Toast::warning(
                "Usage: /think [on|off|low|medium|high|xhigh|max]",
                std::time::Duration::from_secs(3),
            ));
            true
        }
    }
}

/// `/yolo [on|off]` — toggle yolo mode, or show its state.
fn set_yolo(app: &mut App, text: &str) -> bool {
    let args = text.strip_prefix("/yolo").unwrap().trim();
    match parse_bool_arg(args) {
        BoolArg::Empty => {
            let msg = format!("yolo: {}", app.status.yolo);
            app.show_toast(Toast::info(&msg, std::time::Duration::from_secs(3)));
            true
        }
        BoolArg::On => {
            app.push_intent(AppIntent::set_yolo(true));
            true
        }
        BoolArg::Off => {
            app.push_intent(AppIntent::set_yolo(false));
            true
        }
        BoolArg::Other(_) => {
            app.show_toast(Toast::warning(
                "Usage: /yolo [on|off]",
                std::time::Duration::from_secs(3),
            ));
            true
        }
    }
}

/// 压缩进度提示的共用前缀（"进行中"与"消息留在草稿里"两条都从它开头）——
/// `finish_compaction` 按它认领自己那条持久 toast。
const COMPACT_TOAST_PREFIX: &str = "Compacting context";

/// `/compact [instruction]` — compact the context, with an optional focus.
///
/// 手动压缩是会话级**独占**操作（后端在非 idle 时 409 拒绝），所以这里先做三层
/// 本地判据：turn 在飞（含等用户回答 ask）/ 还有没被接受的消息 / 已经有一次压缩
/// 在飞。拒绝时给原因，不静默吞掉命令。
fn compact_session(app: &mut App, text: &str) -> bool {
    if app.compacting {
        app.show_toast(Toast::info(
            "Compaction already in progress",
            std::time::Duration::from_secs(3),
        ));
        return true;
    }
    if app.turn.working {
        // 提示必须说真实步骤：卡片占着 Esc 时第一次 Esc 只关卡片（单一判据
        // `esc_closes_aside`），不能承诺一按就打断。
        let steps = if app.esc_closes_aside() {
            "press Esc to close /btw, then Esc to interrupt, then /compact"
        } else {
            "press Esc to interrupt, then /compact"
        };
        app.show_toast(Toast::warning(
            format!("Session is busy — {steps}"),
            std::time::Duration::from_secs(3),
        ));
        return true;
    }
    if app.chat.pending_len() > 0 {
        app.show_toast(Toast::warning(
            "Wait for the queued message to be accepted before compacting",
            std::time::Duration::from_secs(3),
        ));
        return true;
    }
    // `/compact` 或 `/compact <侧重指令>` —— 指令附加到压缩 prompt。
    let args = text.strip_prefix("/compact").unwrap().trim();
    let instruction = if args.is_empty() {
        None
    } else {
        Some(args.to_string())
    };
    app.compacting = true;
    // 持久 toast：压缩可能跑几十秒，这段时间用户需要一直看得见"发生了什么"
    // （同时他发的消息会被拦下——见 `submit_message`）。
    app.show_toast(Toast::persistent(
        format!("{COMPACT_TOAST_PREFIX}…"),
        ToastKind::Info,
    ));
    app.push_intent(AppIntent::CompactSession { instruction });
    true
}

/// `/btw <question>` — ask a side question about the current context.
///
/// 旁路在**主 turn 飞行中也能问**：不进 inbox、不排队、不改会话状态、不执行工具；答案
/// 只画在聊天带与输入卡之间的卡片里（不进 transcript）。命令在提交路径最前面被拦
/// （`submit_message` 先走命令表），所以「working 时排队」的规则管不到它。
///
/// 本地三条判据：
/// * 空问题 → usage（旁路没有内容可问就什么也不发）；
/// * 没有会话 → 没有可复用的前缀，拒绝（否则卡片会挂在 Running 等一个不会受理的请求）；
/// * 已有一条在飞 → 拦下并把整行原文还给草稿（机制允许并发，一条卡片带是 UI 策略）。
fn ask_aside(app: &mut App, text: &str) -> bool {
    let question = text.strip_prefix("/btw").unwrap_or_default().trim();
    if question.is_empty() {
        app.show_toast(Toast::info(
            "Usage: /btw <question>",
            std::time::Duration::from_secs(3),
        ));
        return true;
    }
    if app.session_id().is_none() {
        crate::app::runner::report_no_session(app);
        return true;
    }
    if app.aside_running() {
        app.restore_draft(Submission::text(text));
        app.show_toast(Toast::warning(
            "Wait for the current /btw to finish",
            std::time::Duration::from_secs(3),
        ));
        return true;
    }
    let request_id = crate::protocol::generate_request_id();
    app.start_aside(request_id.clone(), question.to_owned());
    app.push_intent(AppIntent::AskAside {
        request_id,
        question: question.to_owned(),
    });
    true
}

/// `/reload` — reload agents / config from disk.
fn reload_system(app: &mut App, _text: &str) -> bool {
    app.push_intent(AppIntent::ReloadSystem);
    true
}

/// `/fork <uuid>` — fork the session at a branch target.
fn fork_session(app: &mut App, text: &str) -> bool {
    match parse_string_arg(text, "/fork") {
        Some(uuid) => {
            app.push_intent(AppIntent::ForkSession { target_uuid: uuid });
        }
        None => {
            app.show_toast(Toast::warning(
                "Usage: /fork <uuid>",
                std::time::Duration::from_secs(3),
            ));
        }
    }
    true
}

/// `/rewind <uuid>` — rewind the session to a branch target.
fn rewind_session(app: &mut App, text: &str) -> bool {
    match parse_string_arg(text, "/rewind") {
        Some(uuid) => {
            app.push_intent(AppIntent::RewindSession { target_uuid: uuid });
        }
        None => {
            app.show_toast(Toast::warning(
                "Usage: /rewind <uuid>",
                std::time::Duration::from_secs(3),
            ));
        }
    }
    true
}

/// `/session <id>` (alias `/ss`) — resume a session by id.
fn resume_session(app: &mut App, text: &str) -> bool {
    let id = parse_string_arg(text, "/session").or_else(|| parse_string_arg(text, "/ss"));
    match id {
        Some(id) => {
            app.push_intent(AppIntent::ResumeSession { session_id: id });
        }
        None => {
            app.show_toast(Toast::warning(
                "Usage: /session <id>",
                std::time::Duration::from_secs(3),
            ));
        }
    }
    true
}

/// `/settings` (aliases `/config`, `/set`) — open the settings panel.
///
/// 与 `/model` 不同：设置面板**允许在轮次进行中打开**（provider 重建是 reload-safe 的），
/// cache-first 的打开与后台刷新都在 [`App::open_settings_panel`] 里。
fn open_settings_command(app: &mut App, _text: &str) -> bool {
    app.open_settings_panel();
    true
}
