//! `/btw` 的旁路卡片：本地状态机（认领 / 转相 / 清空）。
//!
//! 卡片本身（样子 + 相）住在 [`crate::ui::aside_card`]；这一层只做「事件与 HTTP 回执怎么落到
//! 那一张卡上」，以及它的生命周期（什么时候丢）。三层事实分开：
//!
//! * **命令**登记卡片（问题在本地，`aside_started` 只带 `purpose`）；
//! * **WS 事件**（`aside_*`）给观感：增量追加、终局覆盖；
//! * **HTTP 回执**是权威兜底：与 `aside_done` 同一条覆盖语义，失败带文案。
//!
//! 三者共用一把钥匙 —— `request_id`（客户端生成、网关回显）。**不匹配的 id 一律忽略**：
//! 旁路事件是会话作用域广播，别的客户端 / 另一个订阅者发的旁路不该画进这张卡。关卡片只
//! 隐藏（v1 无 cancel 面）：请求继续跑，结果回来时认领不到就丢掉。

use super::App;
use crate::protocol::WingEvent;
use crate::ui::aside_card::AsideCard;
use crate::ui::aside_card::AsideOutcome;
use crate::ui::aside_card::Phase;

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

    /// 登记一次新旁路：替换旧卡片（只有一条卡片带）。
    pub(super) fn start_aside(&mut self, request_id: String, question: String) {
        self.aside = Some(AsideCard::new(request_id, question));
        self.mark_dirty();
    }

    /// 关卡片（只隐藏；在飞请求继续跑，它的结果无处可落即丢）。
    ///
    /// 返回是否真的关掉了一张（Esc 阶梯用它判断这一级有没有消费按键）。
    pub(super) fn close_aside(&mut self) -> bool {
        let closed = self.aside.take().is_some();
        if closed {
            self.mark_dirty();
        }
        closed
    }

    /// 刷新 / 切会话 / `/clear`：卡片不持久，直接丢。
    pub(super) fn clear_aside(&mut self) {
        if self.aside.take().is_some() {
            self.mark_dirty();
        }
    }

    /// 认领键：事件与回执的 `request_id` 必须就是这张卡的。
    fn claims_aside(&self, request_id: &str) -> bool {
        self.aside_card()
            .is_some_and(|card| card.request_id == request_id)
    }

    /// `aside_started`：受理信号。卡片由命令登记，问题因此已在本地 —— 这里没有要补的状态，
    /// 只确认 id 归属（不认识的旁路不可能是这张卡的，忽略即可）。
    pub(super) fn on_aside_started(&mut self, request_id: &str) {
        if !self.claims_aside(request_id) {
            tracing::debug!(request_id, "aside_started from an unclaimed request");
        }
    }

    /// `aside_delta`：追加正文（只流正文，不流 reasoning）。
    pub(super) fn on_aside_delta(&mut self, request_id: &str, content: &str) {
        let Some(card) = self.aside.as_mut().filter(|c| c.request_id == request_id) else {
            return;
        };
        card.push_delta(content);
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
    pub(super) fn on_aside_failed(&mut self, request_id: &str, message: &str) {
        let Some(card) = self.aside.as_mut().filter(|c| c.request_id == request_id) else {
            return;
        };
        card.fail(message);
        self.mark_dirty();
    }

    /// 一条 `aside_*` 事件落到卡片上（事件族分派唯一入口，见 `projection`）。
    pub(super) fn project_aside_event(&mut self, event: WingEvent) {
        match event {
            WingEvent::AsideStarted { meta, .. } => {
                let request_id = meta.request_id;
                self.on_aside_started(&request_id);
            }
            WingEvent::AsideDelta { content, meta, .. } => {
                let request_id = meta.request_id;
                self.on_aside_delta(&request_id, &content);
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
                let request_id = meta.request_id;
                self.on_aside_failed(&request_id, &message);
            }
            other => {
                // projection 只为四个 aside 变体调用这里；走到这里说明分派表与变体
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
    /// 与事件同一条认领契约；返回是否认领成功（未认领 = 卡片已关 / 已切会话）。
    pub(super) fn aside_done_receipt(
        &mut self,
        request_id: &str,
        response: &wing_api_client::models::AsideResponse,
    ) -> bool {
        if !self.claims_aside(request_id) {
            return false;
        }
        self.on_aside_done(
            request_id,
            AsideOutcome {
                content: &response.content,
                // HTTP 响应不带 reasoning：`aside_done` 事件那一路才有。
                thinking: None,
                tools_ignored: &response.tools_ignored,
                prompt_tokens: response.usage.prompt_tokens,
                completion_tokens: response.usage.completion_tokens,
                cached_tokens: response.usage.cached_tokens,
            },
        );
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
