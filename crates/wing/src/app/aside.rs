//! `/btw` 的旁路卡片：本地状态机（认领 / 转相 / 清空）。
//!
//! 卡片本身（样子 + 相）住在 [`crate::ui::aside_card`]；这一层只做「事件与 HTTP 回执怎么落到
//! 那一张卡上」，以及它的生命周期（关 / 丢）。三层事实分开：
//!
//! * **命令**登记卡片（问题在本地，`aside_started` 只带 `purpose`）；
//! * **WS 事件**（`aside_*`）给观感：增量追加、终局覆盖；
//! * **HTTP 回执**是权威兜底：与 `aside_done` 同一条覆盖语义，失败带文案。
//!
//! 三者共用一把钥匙 —— `request_id`（客户端生成、网关回显）。**不匹配的 id 一律忽略**：
//! 旁路事件是会话作用域广播，别的客户端 / 另一个订阅者发的旁路不该画进这张卡。关卡片只
//! 隐藏（没有 cancel 面）：请求继续跑，结果回来时认领不到就丢掉。
//!
//! **终局**（Done / Failed）都按"后到者定稿"：事件先到、回执随后（HTTP 200 是权威副本）。
//! 两条路写同一句话（[`failure_line`] 归一文案），所以先后只影响新鲜度，不影响语法。

use super::App;
use crate::protocol::AsideDeltaKind;
use crate::protocol::WingEvent;
use crate::ui::aside_card::AsideCard;
use crate::ui::aside_card::AsideOutcome;
use crate::ui::aside_card::Phase;
use wing_api_client::models::AsideResponse;

impl App {
    /// 当前卡片（`None` = 没有：这是"看不见 = 不存在"的唯一判据）。
    pub(super) fn aside_card(&self) -> Option<&AsideCard> {
        self.aside.as_ref()
    }

    /// 是否有一条旁路在飞 —— UI 策略（飞行中第二个 `/btw` 拦下）读它。
    pub(super) fn aside_running(&self) -> bool {
        self.aside_card()
            .is_some_and(|card| card.phase == Phase::Running)
    }

    /// 这一帧的 Esc 会不会关卡片：**有卡片就关**，与主 turn 是否在飞无关（见
    /// [`super::modal`] 的阶梯：popup → 卡片 → 清草稿 → interrupt）。
    ///
    /// 判据只有这一份：Esc 阶梯（`modal`）与所有「Esc 此刻做什么」的提示文案都读它 ——
    /// 活动栏（`mod` 的 `ActivityRail`）、ask 面板的 placeholder 与页脚图例
    /// （`refresh_ask_placeholder` / `ChatView::set_ask_esc_closes_aside`）、退出与
    /// `/compact` 的 toast。关卡片只是隐藏（[`Self::close_aside`]），不发
    /// `InterruptSession` —— 那会把还在飞的旁路一起取消，也不是用户按 Esc 时想做的事
    /// （想打断 turn 再按一次，那时已经没有卡片了）。
    ///
    /// 判的是**状态**（卡片在不在），不是「画不画得出来」：窄 / 矮终端把卡片挤掉时
    /// 它仍然占这一档（再按一次才打断）。Esc 的含义不该随一次 resize 变。
    pub(super) fn esc_closes_aside(&self) -> bool {
        self.aside_card().is_some()
    }

    /// 登记一次新旁路：替换旧卡片（只有一条卡片带）。
    pub(super) fn start_aside(&mut self, request_id: String, question: String) {
        self.aside = Some(AsideCard::new(request_id, question));
        self.sync_escape_hints();
        self.mark_dirty();
    }

    /// 关卡片（只隐藏；在飞请求继续跑，它的结果无处可落即丢）。
    pub(super) fn close_aside(&mut self) {
        if self.aside.take().is_some() {
            self.sync_escape_hints();
            self.mark_dirty();
        }
    }

    /// 刷新 / 切会话 / `/clear`：卡片不持久，直接丢。
    pub(super) fn clear_aside(&mut self) {
        if self.aside.take().is_some() {
            self.sync_escape_hints();
            self.mark_dirty();
        }
    }

    /// 卡片出现 / 消失之后，把「Esc 此刻做什么」的那些**缓存过的**提示跟上。
    ///
    /// 读的是同一条判据 [`Self::esc_closes_aside`]（与 Esc 阶梯、活动栏同一份）：
    /// * ask 面板的 placeholder（`refresh_ask_placeholder`，可安全重复调用）；
    /// * transcript 里 ask 面板的页脚图例（`Esc interrupt` ↔ `Esc closes /btw`，
    ///   `ChatView::set_ask_esc_closes_aside` 自己按值变化作废缓存行）。
    ///
    /// 活动栏与 toast 是每帧 / 每次现算的，不需要在这里刷新。
    fn sync_escape_hints(&mut self) {
        self.refresh_ask_placeholder();
        self.chat.set_ask_esc_closes_aside(self.esc_closes_aside());
    }

    /// 认领键：事件与回执的 `request_id` 必须就是这张卡的。
    fn claims_aside(&self, request_id: &str) -> bool {
        self.aside_card()
            .is_some_and(|card| card.request_id == request_id)
    }

    /// `aside_delta`（`kind = text`）：追加正文。
    pub(super) fn on_aside_delta(&mut self, request_id: &str, content: &str) {
        let Some(card) = self.aside.as_mut().filter(|c| c.request_id == request_id) else {
            return;
        };
        card.push_delta(content);
        self.mark_dirty();
    }

    /// `aside_delta`（`kind = reasoning`）：追加思考 —— 等待态显示它的最近两行。
    pub(super) fn on_aside_thinking(&mut self, request_id: &str, content: &str) {
        let Some(card) = self.aside.as_mut().filter(|c| c.request_id == request_id) else {
            return;
        };
        card.push_thinking(content);
        self.mark_dirty();
    }

    /// `aside_done`：终局。`content` 是权威全文 —— 覆盖本地累积（漏帧兜底）。
    pub(super) fn on_aside_done(&mut self, request_id: &str, outcome: AsideOutcome<'_>) {
        let Some(card) = self.aside.as_mut().filter(|c| c.request_id == request_id) else {
            return;
        };
        card.finish(outcome);
        self.mark_dirty();
    }

    /// `aside_failed`：失败可见（文案进正文，error 色）。
    ///
    /// 事件与回执都走这里，文案先过 [`failure_line`]：后端 500 的 detail 自己就带
    /// `aside failed: ` 前缀，直接拼会得到 `Aside failed: aside failed: …`。
    pub(super) fn on_aside_failed(&mut self, request_id: &str, message: &str) {
        let Some(card) = self.aside.as_mut().filter(|c| c.request_id == request_id) else {
            return;
        };
        card.fail(failure_line(message));
        self.mark_dirty();
    }

    /// 一条 `aside_*` 事件落到卡片上（事件族分派唯一入口，见 `projection`）。
    pub(super) fn project_aside_event(&mut self, event: WingEvent) {
        match event {
            // 受理信号：卡片由命令登记（问题在本地），没有要补的状态 —— 只确认 id
            // 归属，别条旁路的 started 不该在这张卡上留下任何痕迹。
            WingEvent::AsideStarted { meta, .. } => {
                if !self.claims_aside(&meta.request_id) {
                    tracing::debug!(
                        request_id = %meta.request_id,
                        "aside_started from an unclaimed request"
                    );
                }
            }
            WingEvent::AsideDelta {
                kind,
                content,
                meta,
                ..
            } => {
                // 两条通道按 `kind` 穷尽分流（封闭词表：没有"未知值"这一支）。
                match kind {
                    AsideDeltaKind::Text => self.on_aside_delta(&meta.request_id, &content),
                    AsideDeltaKind::Reasoning => {
                        self.on_aside_thinking(&meta.request_id, &content);
                    }
                }
            }
            WingEvent::AsideDone {
                content,
                reasoning_content,
                tools_ignored,
                prompt_tokens,
                completion_tokens,
                cached_tokens,
                meta,
                ..
            } => {
                self.on_aside_done(
                    &meta.request_id,
                    AsideOutcome {
                        content: &content,
                        thinking: reasoning_content.as_deref(),
                        tools_ignored: &tools_ignored,
                        prompt_tokens,
                        completion_tokens,
                        cached_tokens,
                    },
                );
            }
            WingEvent::AsideFailed { message, meta, .. } => {
                self.on_aside_failed(&meta.request_id, &message);
            }
            other => {
                // `projection` 只为四个 aside 变体调用这里；走到这里说明分派表与变体
                // 集合脱节了，记一笔而不是假装处理过。
                tracing::debug!(
                    event_type = other.event_type(),
                    "project_aside_event called with a non-aside event"
                );
            }
        }
    }

    /// HTTP 回执（`FetchPayload::AsideDone`）落到卡片上。
    ///
    /// 与事件同一条认领契约；返回是否认领成功（未认领 = 卡片已关 / 已切会话 /
    /// 被快照换掉 —— 调用方据此留一条 trace，别让丢弃变成零痕迹）。
    pub(super) fn aside_done_receipt(
        &mut self,
        request_id: &str,
        response: &AsideResponse,
    ) -> bool {
        if !self.claims_aside(request_id) {
            return false;
        }
        self.on_aside_done(request_id, outcome_of(response));
        true
    }

    /// HTTP 失败回执（`FetchPayload::AsideFailed`）：文案进正文，相转 Failed。
    pub(super) fn aside_failed_receipt(&mut self, request_id: &str, message: &str) -> bool {
        if !self.claims_aside(request_id) {
            return false;
        }
        self.on_aside_failed(request_id, message);
        true
    }
}

/// 回执 → 卡片的字段映射（同一个 `AsideResponse` 只在这里解包一次）。
///
/// `thinking` 恒 `None`：响应没有 reasoning —— 那条只从 `aside_done` 事件来，
/// 而 [`AsideCard::finish`] 只在 `Some` 时覆盖它，所以两条路先后到达都不会丢掉它。
fn outcome_of(response: &AsideResponse) -> AsideOutcome<'_> {
    AsideOutcome {
        content: &response.content,
        thinking: None,
        tools_ignored: &response.tools_ignored,
        prompt_tokens: response.usage.prompt_tokens,
        completion_tokens: response.usage.completion_tokens,
        cached_tokens: response.usage.cached_tokens,
    }
}

/// 失败文案的唯一拼装点：一句 `Aside failed: …`（或 `Aside cancelled: …`）。
///
/// 两个来源都会来：回执（[`super::runner`] 的 `aside_failure_message` 已分过类，自带
/// 标签）与 `aside_failed` 事件（后端原文，通常没有标签）。两件归一化都在这里：
///
/// * 剥掉重复的标签 —— 后端 500 的 detail 自己就是 `aside failed: {e}`，"标签 + 原因"
///   会叠出两个前缀；
/// * **被 interrupt 的原因统一说 cancelled** —— 同一次取消，事件路径拿到的是后端原文
///   `interrupted`，409 回执拿到的是 `aside interrupted`；不归一的话，用户看到的动词
///   会随"哪条先到"变。
fn failure_line(message: &str) -> String {
    let mut reason = message.trim();
    let mut cancelled = false;
    loop {
        if let Some(rest) = strip_ascii_prefix(reason, "aside cancelled:") {
            cancelled = true;
            reason = rest.trim_start();
            continue;
        }
        if let Some(rest) = strip_ascii_prefix(reason, "aside failed:") {
            reason = rest.trim_start();
            continue;
        }
        break;
    }
    // 取消（不是失败）：两种后端拼法归一到同一句。
    if matches!(
        reason.to_ascii_lowercase().as_str(),
        "interrupted" | "aside interrupted"
    ) {
        cancelled = true;
        reason = "interrupted";
    }
    let label = if cancelled {
        "Aside cancelled"
    } else {
        "Aside failed"
    };
    if reason.is_empty() {
        return label.to_owned();
    }
    format!("{label}: {reason}")
}

/// 去掉一个 **ASCII** 前缀（大小写不敏感），返回其余部分。
///
/// 只在字节前缀全部命中 ASCII 时切片：`prefix.len()` 因此在字符边界上（中文原因不会
/// 被切成半个字）。
fn strip_ascii_prefix<'a>(text: &'a str, prefix: &str) -> Option<&'a str> {
    let head = text.as_bytes().get(..prefix.len())?;
    if head.eq_ignore_ascii_case(prefix.as_bytes()) {
        Some(&text[prefix.len()..])
    } else {
        None
    }
}
