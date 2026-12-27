//! Session replay — parse SyncSession messages into ChatCells.
//!
//! Converts the message history from a SyncSessionEvent into
//! UI cells for display in the chat view. Both payload shapes decode through
//! the shared handwritten mirrors — no shadow structs live here:
//!
//! - message projection (`messages` / `uncommitted`) → [`SessionMessage`];
//! - fact-event nodes (`events`) → [`WingEvent`], the same typed decoder as
//!   the live stream (unknown types fall back to `Unknown`).

use std::collections::HashSet;

use serde::Deserialize as _;

use crate::protocol::SessionMessage;
use crate::protocol::WingEvent;
use crate::shared::constants::TOOL_TODO;
use crate::shared::panels::ask::AskPanel;
use crate::ui::cells::diff_view::DiffView;
use crate::ui::cells::thinking::ThinkingBlock;
use crate::ui::cells::todo_msg::TodoMessage;
use crate::ui::cells::tool_call::ToolCallBlock;
use crate::ui::chat_view::media;
use crate::ui::chat_view::{ChatCell, ChatView};

/// Where the ask cards of a replayed transcript belong.
///
/// **Invariant**: every insertion made during the event pass must report its
/// index back here (`shift`). Two fallbacks deliberately do not: the unknown-diff
/// and `uncommitted_tools` paths both `push` (append), which can only put a cell
/// at or after every live anchor — an anchor recorded earlier in the same pass
/// keeps pointing at the cell it meant.
///
/// Live pushes an ask card the moment its event arrives, i.e. **mid-transcript**
/// (right after the cells of the message that issued the `AskUserQuestion`
/// call). The replay gets `messages` and `events` as two lists, so it must be
/// told that position: the message pass records it while it walks the
/// projections, the event pass consumes it. Without this an answered ask — whose
/// `pending` record is filtered out of the snapshot by the waiter rule — would
/// append its card after the whole transcript, and a resume would read
/// differently from the live view it is supposed to reproduce.
#[derive(Debug, Default)]
pub struct AskAnchors(Vec<(String, usize)>);

impl AskAnchors {
    /// Record the chain position of an `AskUserQuestion` call (`chat.len()` at
    /// the point the card belongs, i.e. after the issuing message's cells).
    fn record(&mut self, tool_call_id: &str, at: usize) {
        self.0.push((tool_call_id.to_string(), at));
    }

    /// A cell was inserted at `at`: every recorded position at or after it moved
    /// one to the right (so a second record with the same id lands just after the
    /// first one's card).
    fn shift(&mut self, at: usize) {
        for (_, position) in &mut self.0 {
            if *position >= at {
                *position += 1;
            }
        }
    }

    fn position(&self, tool_call_id: &str) -> Option<usize> {
        self.0
            .iter()
            .find(|(id, _)| id == tool_call_id)
            .map(|(_, at)| *at)
    }
}

#[derive(Default)]
pub(super) struct ReplayedAsks {
    pub(super) panels: Vec<AskPanel>,
    pub(super) repeated_uuids: HashSet<String>,
}

impl ReplayedAsks {
    pub(super) fn into_pending(self) -> impl Iterator<Item = AskPanel> {
        self.panels.into_iter().filter(|panel| !panel.is_settled())
    }
}

/// Replay durable fact-event nodes onto the message-rendered chat view.
///
/// Capability dispatch — render the types that have a renderer, skip the rest
/// (forward tolerant). There is NO policy whitelist: the backend already
/// filters the chain down to fact events (`FACT_EVENTS` + pending asks), so the
/// frontend never encodes "this type is a Message twin, skip it". Adding a new
/// fact event later only needs a renderer arm here, no allow/deny registry.
///
/// Events are anchored by `tool_call_id` onto the ToolCall cells built from the
/// message projection (`messages` + `uncommitted`). The assembly order
/// (`messages → uncommitted → uncommitted_tools → events`) guarantees a diff's
/// anchor cell already exists — the producing tool_use block is *finalized*, so
/// it is in the projection. Unknown anchor (e.g. the assistant message was
/// compacted away) falls back to append, mirroring the live-path DiffContent
/// handler.
///
/// Returns the rendered ask panels that can still accept answers.
///
/// Closes the replay assembly by dropping the separators this two-pass order
/// made stale ([`ChatView::drop_stale_separators`]): the events pass anchors
/// derived cells (diffs) *behind* the separator the message pass inserted, a
/// position live can never produce.
pub fn replay_events(
    chat: &mut ChatView,
    events: &[serde_json::Value],
    anchors: &mut AskAnchors,
) -> Vec<AskPanel> {
    replay_events_with_asks(chat, events, anchors)
        .into_pending()
        .collect()
}

/// Keep round identity evidence from replay until the app restores progress.
pub(super) fn replay_events_with_asks(
    chat: &mut ChatView,
    events: &[serde_json::Value],
    anchors: &mut AskAnchors,
) -> ReplayedAsks {
    let mut asks = ReplayedAsks::default();
    let mut seen_rounds = HashSet::new();
    for ev_val in events {
        // Decoded through the shared WingEvent mirror — the event types the
        // frontend does not know fall back to `Unknown` via `#[serde(other)]`.
        let ev = match WingEvent::deserialize(ev_val) {
            Ok(e) => e,
            Err(e) => {
                let event_type = ev_val.get("type").and_then(|v| v.as_str()).unwrap_or("");
                let uuid = ev_val.get("uuid").and_then(|v| v.as_str()).unwrap_or("");
                tracing::warn!(
                    event_type,
                    uuid,
                    "history record skipped (unreadable replay event): {e}"
                );
                continue;
            }
        };
        match ev {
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
                match chat.insert_after_tool_call(&tool_call_id, ChatCell::Diff(diff)) {
                    // Unknown anchor — same fallback as the live DiffContent handler.
                    Err(cell) => chat.push(*cell),
                    Ok(at) => anchors.shift(at),
                }
            }
            WingEvent::Ask {
                uuid,
                tool_call_id,
                questions,
                ..
            } => {
                if questions.is_empty() {
                    // Nothing to render and nothing to answer: the live path
                    // answers such a payload cancelled, so a replay only notes
                    // that this ask was not answerable.
                    tracing::warn!(
                        tool_call_id = %tool_call_id,
                        "replayed ask carries no questions; skipped"
                    );
                    continue;
                }
                if let Some(uuid) = uuid.as_deref().filter(|uuid| !uuid.trim().is_empty())
                    && !tool_call_id.trim().is_empty()
                    && !seen_rounds.insert((tool_call_id.clone(), uuid.to_owned()))
                {
                    asks.repeated_uuids.insert(uuid.to_owned());
                    tracing::warn!(%tool_call_id, uuid, "duplicate ask round in session history");
                    continue;
                }
                // Same construction entry as the live path, so the cell
                // rendering and the registered reply state cannot disagree.
                let panel = AskPanel::new(tool_call_id, questions).with_event_uuid(uuid);
                let at = anchors.position(&panel.tool_call_id);
                let index = chat.place_ask(panel.clone(), at);
                anchors.shift(index);
                asks.panels.push(panel);
            }
            WingEvent::AskSettled {
                tool_call_id,
                questions,
                state,
                answer,
                ..
            } => {
                // The finished half of an ask round: rendered as a read-only card through the very entry the live lane
                // uses, so live and resume cannot disagree. Nothing is registered (it was never answerable); the anchor
                // keeps the card where live drew it.
                let pending = asks
                    .panels
                    .iter_mut()
                    .find(|panel| panel.tool_call_id == tool_call_id && !panel.is_settled());
                if questions.is_empty() && pending.is_none() {
                    // Live answered this one cancelled on the spot and left this
                    // line; the record must leave the same one (nothing else can
                    // render it — an empty card has no questions to draw).
                    chat.push(ChatCell::WarningMessage(
                        super::ASK_WITHOUT_QUESTIONS_WARNING.into(),
                    ));
                    continue;
                }
                let at = anchors.position(&tool_call_id);
                if let Some(index) =
                    chat.settle_ask(&tool_call_id, &questions, state, answer.as_deref(), at)
                {
                    anchors.shift(index);
                } else if let Some(panel) = pending {
                    panel.settle(state, answer);
                }
            }
            // No renderer for this type → skip (forward tolerant).
            other => {
                tracing::debug!(
                    event_type = %other.event_type(),
                    "no replay renderer, skipping"
                );
            }
        }
    }
    // The message pass may have inserted a separator that this pass then
    // slipped a diff behind — live never has one (see the method).
    chat.drop_stale_separators();
    asks
}

/// Replay session messages into the chat view.
///
/// Line counts are computed at render time by `Paragraph::line_count(width)`,
/// so no batch optimization is needed here.
pub fn replay_messages(
    chat: &mut ChatView,
    messages: &[serde_json::Value],
    anchors: &mut AskAnchors,
) {
    // `tool_call_id`s of AskUserQuestion calls: they get no tool card (the ask
    // event owns the card), so their results must not fall through to the
    // orphan branch below — same rule as the live `handle_tool_result`.
    let mut ask_calls: HashSet<String> = HashSet::new();
    for msg_val in messages {
        // Decoded through the shared SessionMessage mirror: missing optional
        // fields default, null optional fields count as absent, and a payload
        // that is not a Message projection is skipped (forward tolerant).
        let msg = match SessionMessage::from_json(msg_val) {
            Ok(m) => m,
            Err(e) => {
                tracing::warn!("Failed to decode replay message: {e}");
                continue;
            }
        };

        // 按值拆开：正文 / 图片 / 工具调用都直接移动进 cell，重放没有第二个读者
        // （切会话时这条路径要把整份历史投影一遍）。
        let SessionMessage {
            role,
            uuid,
            content,
            media,
            reasoning_content,
            tool_calls,
            tool_call_id,
            tool_success,
            sender,
            origin_session_id,
        } = msg;

        match role.as_str() {
            "user" => {
                let body = media::UserMessageBody::new(content, media)
                    .with_sender(sender, origin_session_id);
                chat.push_committed_user_message(uuid, body);
            }
            "assistant" => {
                // Cell order mirrors the live stream (reasoning → text → tool calls): `push` inserts the ReAct
                // separator whenever a text/thinking cell follows a ToolCall, so pushing calls first put the
                // announcement below its own cards. Known limitation: text after a tool_use is not recoverable.

                // Reasoning content (thinking).
                if let Some(reasoning) = &reasoning_content
                    && !reasoning.is_empty()
                {
                    let mut block = ThinkingBlock::new();
                    block.append(reasoning);
                    chat.push(ChatCell::Thinking(block));
                }

                // Assistant text content.
                if !content.is_empty() {
                    chat.push(ChatCell::AssistantMessage(content));
                }

                // Tool calls.
                let mut call_ids: Vec<String> = Vec::new();
                for tc in tool_calls.unwrap_or_default() {
                    if !super::draws_tool_card(&tc.name) {
                        // 一张 ask 只留一张卡：AskUserQuestion 的工具卡在两条路径
                        // 都不出现（它的卡来自 ask 事件）。
                        ask_calls.insert(tc.id.clone());
                        call_ids.push(tc.id);
                        continue;
                    }
                    let block = ToolCallBlock::new(
                        tc.name,
                        tc.arguments.unwrap_or(serde_json::Value::Null),
                        tc.id.clone(),
                    );
                    call_ids.push(tc.id);
                    chat.push(ChatCell::ToolCall(block));
                }
                // Where this message's cells end — the ask cards of **any** of its calls belong there: live pushes a
                // card when the ask event arrives, i.e. once every call of the message has been drawn. Any tool can
                // ask, so this is recorded per call; an unclaimed anchor is inert.
                for tool_call_id in call_ids {
                    anchors.record(&tool_call_id, chat.len());
                }
            }
            "tool" => {
                // Match tool result to its call, addressed by id — tool
                // messages are persisted in completion order (concurrent
                // execution), so positional pairing is not possible.
                let Some(tool_call_id) = tool_call_id else {
                    continue;
                };
                if ask_calls.contains(&tool_call_id) {
                    // 它的调用没有卡（见上），结果也没有地方落——不是孤儿。
                    continue;
                }
                let Some(idx) = chat.tool_call_index(&tool_call_id) else {
                    // Orphan tool result — render as system message.
                    chat.push(ChatCell::SystemMessage(format!(
                        "Tool result (orphan): {content}"
                    )));
                    continue;
                };

                let success = tool_success.unwrap_or(true);
                chat.set_tool_result_by_index(idx, content, success);

                if success
                    && let ChatCell::ToolCall(block) = chat.cells[idx].cell()
                    && block.tool_name == TOOL_TODO
                    && let Some(todo) = TodoMessage::from_tool_args(&block.tool_args)
                    && let Ok(at) = chat.insert_after_tool_call(&tool_call_id, ChatCell::Todo(todo))
                {
                    anchors.shift(at);
                }
            }
            _ => {
                tracing::debug!("Unknown role in replay: {role}");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn test_replay_user_message() {
        let mut chat = ChatView::new();
        let messages = vec![json!({"role": "user", "content": "hello"})];
        replay_messages(&mut chat, &messages, &mut AskAnchors::default());
        assert_eq!(chat.len(), 1);
        // 无 media 的红线：cell 的文本**就是**正文（快路径恒等，逐字节不变）。
        assert!(matches!(
            chat.cells[0].cell(),
            ChatCell::UserMessage(text) if text.text == "hello"
        ));
    }

    /// resume 路径的发送方标注：字段随 history 投影过来，画在气泡内容的第一行；
    /// 正文（以及没有该字段的旧记录）一个字节都不变。
    #[test]
    fn test_replay_user_message_from_another_session_is_labelled() {
        let mut chat = ChatView::new();
        let messages = vec![
            json!({
                "role": "user",
                "content": "done: all green",
                "origin_session_id": "20261015-211837-child"
            }),
            json!({"role": "user", "content": "typed by me"}),
        ];
        replay_messages(&mut chat, &messages, &mut AskAnchors::default());

        let ChatCell::UserMessage(theirs) = chat.cells[0].cell() else {
            panic!("expected a user message");
        };
        assert_eq!(theirs.text, "done: all green", "正文原样");
        assert_eq!(
            theirs.origin_session_id.as_deref(),
            Some("20261015-211837-child")
        );
        assert_eq!(
            theirs.sender_label().as_deref(),
            Some("↳ from 20261015-211837-child")
        );

        let ChatCell::UserMessage(mine) = chat.cells[1].cell() else {
            panic!("expected a user message");
        };
        assert!(mine.sender_label().is_none(), "人自己的消息不标注");
    }

    #[test]
    fn test_replay_user_message_media_is_an_extra_line() {
        let mut chat = ChatView::new();
        let messages = vec![json!({
            "role": "user",
            "content": "看这两张",
            "media": [
                {"id": "a".repeat(64), "mime": "image/jpeg", "bytes": 393216,
                 "width": 1024, "height": 768, "name": null},
                {"id": "b".repeat(64), "mime": "image/png", "bytes": 7,
                 "width": 8, "height": 8, "name": null}
            ]
        })];
        replay_messages(&mut chat, &messages, &mut AskAnchors::default());
        assert_eq!(chat.len(), 1);
        assert!(
            matches!(
                chat.cells[0].cell(),
                ChatCell::UserMessage(body)
                    if body.text == "看这两张" && body.media.len() == 2
            ),
            "正文之后一行一张标签（消息内编号）"
        );
    }

    #[test]
    fn test_replay_picture_only_message_is_a_user_cell() {
        // 纯图消息（正文为空、media 非空）是一条合法消息，必须进历史——修复前它
        // 因为 `content.is_empty()` 被整个丢掉。
        let mut chat = ChatView::new();
        let messages = vec![json!({
            "role": "user",
            "content": "",
            "media": [{"id": "a".repeat(64), "mime": "image/jpeg", "bytes": 7,
                       "width": 8, "height": 8, "name": null}]
        })];
        replay_messages(&mut chat, &messages, &mut AskAnchors::default());
        assert_eq!(chat.len(), 1);
        let ChatCell::UserMessage(body) = chat.cells[0].cell() else {
            panic!("expected a user message");
        };
        assert!(body.text.is_empty());
        assert_eq!(body.media.len(), 1, "引用随消息一起重放");
        assert_eq!(body.label_text(), "[Image #1 8×8 7B]", "纯图消息的文本形态");
    }

    #[test]
    fn test_replay_malformed_media_still_renders_the_text() {
        // 坏媒体条目只花掉一行标签，不花掉整条消息（宽容解析）。
        let mut chat = ChatView::new();
        let messages = vec![json!({
            "role": "user",
            "content": "hello",
            "media": ["not a ref"]
        })];
        replay_messages(&mut chat, &messages, &mut AskAnchors::default());
        assert_eq!(chat.len(), 1);
        assert!(matches!(
            chat.cells[0].cell(),
            ChatCell::UserMessage(text) if text.text == "hello"
        ));
    }

    #[test]
    fn test_replay_assistant_with_thinking() {
        let mut chat = ChatView::new();
        let messages = vec![json!({
            "role": "assistant",
            "reasoning_content": "Let me think...",
            "content": "Here is my answer."
        })];
        replay_messages(&mut chat, &messages, &mut AskAnchors::default());
        assert_eq!(chat.len(), 2);
        assert!(matches!(chat.cells[0].cell(), ChatCell::Thinking(_)));
        assert!(matches!(
            chat.cells[1].cell(),
            ChatCell::AssistantMessage(_)
        ));
    }

    /// Cell names for order assertions (replay-vs-live parity).
    fn cell_kinds(chat: &ChatView) -> Vec<&'static str> {
        chat.cells
            .iter()
            .map(|c| match c.cell() {
                ChatCell::Thinking(_) => "thinking",
                ChatCell::AssistantMessage(_) => "assistant",
                ChatCell::ToolCall(_) => "tool_call",
                ChatCell::Separator => "separator",
                _ => "other",
            })
            .collect()
    }

    #[test]
    fn test_replay_assistant_cell_order_matches_live_stream() {
        // The live lane renders in stream order: reasoning → text → tool calls. Replay used to push the calls first
        // (the order its own code happened to list them in), so a text that announces its tool calls sat BELOW them.
        let mut chat = ChatView::new();
        let messages = vec![json!({
            "role": "assistant",
            "reasoning_content": "let me look",
            "content": "Reading the file now.",
            "tool_calls": [{
                "id": "tc1",
                "name": "Read",
                "arguments": {"path": "main.rs"}
            }]
        })];
        replay_messages(&mut chat, &messages, &mut AskAnchors::default());

        assert_eq!(
            cell_kinds(&chat),
            vec!["thinking", "assistant", "tool_call"]
        );
        assert!(
            matches!(
                chat.cells[1].cell(),
                ChatCell::AssistantMessage(text) if text == "Reading the file now."
            ),
            "the announcement must sit directly above the calls it announces"
        );
    }

    #[test]
    fn test_replay_react_separator_lands_between_turns_not_inside_a_message() {
        // Two turns, each announcing its tool calls in text. The only ReAct separator is the one before the second
        // turn's thinking block — the buggy call-then-text order grew a second one between each sentence and the
        // calls it announced.
        let mut chat = ChatView::new();
        let messages = vec![
            json!({
                "role": "assistant",
                "reasoning_content": "turn one",
                "content": "Listing the directory.",
                "tool_calls": [{"id": "tc1", "name": "Bash", "arguments": {"command": "ls"}}]
            }),
            json!({"role": "tool", "tool_call_id": "tc1", "content": "a.txt"}),
            json!({
                "role": "assistant",
                "reasoning_content": "turn two",
                "content": "Now reading a.txt.",
                "tool_calls": [{"id": "tc2", "name": "Read", "arguments": {"path": "a.txt"}}]
            }),
        ];
        replay_messages(&mut chat, &messages, &mut AskAnchors::default());

        assert_eq!(
            cell_kinds(&chat),
            vec![
                "thinking",
                "assistant",
                "tool_call",
                "separator", // turn boundary — before the next turn's thinking
                "thinking",
                "assistant",
                "tool_call",
            ]
        );
    }

    #[test]
    fn test_replay_tool_result_without_status_displays_success() {
        let mut chat = ChatView::new();
        let messages = vec![
            json!({
                "role": "assistant",
                "content": "",
                "tool_calls": [{
                    "id": "tc1",
                    "name": "Read",
                    "arguments": {"path": "main.rs"}
                }]
            }),
            json!({
                "role": "tool",
                "tool_call_id": "tc1",
                "content": "fn main() {}"
            }),
        ];
        replay_messages(&mut chat, &messages, &mut AskAnchors::default());
        assert_eq!(chat.len(), 1);
        if let ChatCell::ToolCall(block) = chat.cells[0].cell() {
            assert_eq!(block.tool_name, "Read");
            assert!(block.result.is_some());
            assert_eq!(
                block.status,
                crate::ui::cells::tool_call::ToolStatus::Success
            );
        } else {
            panic!("Expected ToolCall");
        }
    }

    #[test]
    fn test_replay_orphan_tool_result() {
        let mut chat = ChatView::new();
        let messages = vec![json!({
            "role": "tool",
            "tool_call_id": "nonexistent",
            "content": "orphan result"
        })];
        replay_messages(&mut chat, &messages, &mut AskAnchors::default());
        assert_eq!(chat.len(), 1);
        assert!(matches!(chat.cells[0].cell(), ChatCell::SystemMessage(_)));
    }

    #[test]
    fn test_replay_empty_content() {
        let mut chat = ChatView::new();
        let messages = vec![
            json!({"role": "user", "content": ""}),
            json!({"role": "assistant", "content": ""}),
        ];
        replay_messages(&mut chat, &messages, &mut AskAnchors::default());
        assert_eq!(chat.len(), 0); // Empty messages should be skipped
    }

    #[test]
    fn test_replay_invalid_message() {
        let mut chat = ChatView::new();
        let messages = vec![json!({"invalid": "message"})];
        replay_messages(&mut chat, &messages, &mut AskAnchors::default());
        assert_eq!(chat.len(), 0); // Should skip invalid messages
    }

    // ── SessionMessage tolerance (pinned, decoding moved to protocol/) ──

    #[test]
    fn test_replay_message_missing_fields_default() {
        // A projection with only a role decodes — every other field defaults
        // (empty content produces no cell).
        let mut chat = ChatView::new();
        let messages = vec![json!({"role": "user"}), json!({"role": "assistant"})];
        replay_messages(&mut chat, &messages, &mut AskAnchors::default());
        assert_eq!(chat.len(), 0);
    }

    #[test]
    fn test_replay_message_null_optionals_tolerated() {
        // `tool_calls: null` / `reasoning_content: null` count as absent —
        // the message still renders its text.
        let mut chat = ChatView::new();
        let messages = vec![json!({
            "role": "assistant",
            "content": "text",
            "reasoning_content": null,
            "tool_calls": null,
            "tool_call_id": null
        })];
        replay_messages(&mut chat, &messages, &mut AskAnchors::default());
        assert_eq!(chat.len(), 1);
        assert!(matches!(
            chat.cells[0].cell(),
            ChatCell::AssistantMessage(_)
        ));
    }

    #[test]
    fn test_replay_empty_tool_calls_array_renders_no_tool_call() {
        let mut chat = ChatView::new();
        let messages = vec![json!({"role": "assistant", "content": "x", "tool_calls": []})];
        replay_messages(&mut chat, &messages, &mut AskAnchors::default());
        assert_eq!(chat.len(), 1);
        assert!(matches!(
            chat.cells[0].cell(),
            ChatCell::AssistantMessage(_)
        ));
    }

    #[test]
    fn test_replay_message_without_role_is_skipped() {
        // No role → empty role → unknown-role skip (the old shadow struct
        // failed the whole decode here; the visible result is the same).
        let mut chat = ChatView::new();
        let messages = vec![json!({"content": "no role here"})];
        replay_messages(&mut chat, &messages, &mut AskAnchors::default());
        assert_eq!(chat.len(), 0);
    }

    #[test]
    fn test_replay_unknown_role_is_skipped() {
        let mut chat = ChatView::new();
        let messages = vec![json!({"role": "system", "content": "skipped"})];
        replay_messages(&mut chat, &messages, &mut AskAnchors::default());
        assert_eq!(chat.len(), 0);
    }

    #[test]
    fn test_replay_empty_payloads_are_noop() {
        let mut chat = ChatView::new();
        let empty: Vec<serde_json::Value> = Vec::new();
        replay_messages(&mut chat, &empty, &mut AskAnchors::default());
        let asks = replay_events(&mut chat, &empty, &mut AskAnchors::default());
        assert_eq!(chat.len(), 0);
        assert!(asks.is_empty());
    }

    #[test]
    fn test_replay_tool_outcomes_follow_call_ids() {
        use crate::ui::cells::tool_call::ToolStatus;

        let WingEvent::SyncSession(snapshot) = crate::protocol::history_wire_fixture() else {
            panic!("expected sync_session fixture");
        };
        let mut chat = ChatView::new();
        replay_messages(&mut chat, &snapshot.messages, &mut AskAnchors::default());

        let expected = [
            ("tc-history-a", ToolStatus::Success),
            ("tc-history-b", ToolStatus::Failed),
            ("tc-history-c", ToolStatus::Success),
        ];
        let calls: Vec<_> = chat
            .cells
            .iter()
            .filter_map(|cell| match cell.cell() {
                ChatCell::ToolCall(block) => Some(block),
                ChatCell::Todo(_) => panic!("failed TodoWrite created a todo list"),
                _ => None,
            })
            .collect();
        assert_eq!(calls.len(), expected.len());
        for (block, (id, status)) in calls.into_iter().zip(expected) {
            assert_eq!(block.tool_call_id, id);
            assert_eq!(block.status, status, "{id}");
            assert_eq!(block.result.as_deref(), Some("fixture tool output"), "{id}");
            if status == ToolStatus::Failed {
                assert_eq!(block.tool_name, TOOL_TODO);
                assert!(TodoMessage::from_tool_args(&block.tool_args).is_some());
            }
        }
    }

    #[test]
    fn test_replay_todo_write_renders_tool_call_and_todo_message() {
        let mut chat = ChatView::new();
        let messages = vec![
            json!({
                "role": "assistant",
                "content": "",
                "tool_calls": [{
                    "id": "tc_todo",
                    "name": "TodoWrite",
                    "arguments": {
                        "todos": [
                            {"content": "task 1", "status": "completed"},
                            {"content": "task 2", "status": "in_progress"}
                        ]
                    }
                }]
            }),
            json!({
                "role": "tool",
                "tool_call_id": "tc_todo",
                "content": "Todo updated."
            }),
        ];
        replay_messages(&mut chat, &messages, &mut AskAnchors::default());
        assert_eq!(chat.len(), 2);
        // First: ToolCallBlock (shows tool name + status).
        assert!(
            matches!(chat.cells[0].cell(), ChatCell::ToolCall(_)),
            "Expected ToolCallBlock"
        );
        // Second: TodoMessage (shows the list).
        assert!(
            matches!(chat.cells[1].cell(), ChatCell::Todo(_)),
            "Expected TodoMessage"
        );
    }

    #[test]
    fn test_replay_todo_anchored_under_out_of_order_results() {
        // Concurrent execution: results are persisted in completion order
        // (Bash finished first), but the Todo cell must still land directly
        // after its own TodoWrite ToolCall cell.
        let mut chat = ChatView::new();
        let messages = vec![
            json!({
                "role": "assistant",
                "content": "",
                "tool_calls": [
                    {
                        "id": "tc_todo",
                        "name": "TodoWrite",
                        "arguments": {
                            "todos": [{"content": "task", "status": "pending"}]
                        }
                    },
                    {
                        "id": "tc_bash",
                        "name": "Bash",
                        "arguments": {"command": "ls"}
                    }
                ]
            }),
            // Bash result arrives first (faster completion).
            json!({
                "role": "tool",
                "tool_call_id": "tc_bash",
                "content": "file.txt"
            }),
            json!({
                "role": "tool",
                "tool_call_id": "tc_todo",
                "content": "Todo updated."
            }),
        ];
        replay_messages(&mut chat, &messages, &mut AskAnchors::default());
        assert_eq!(chat.len(), 3);
        // Order: ToolCall(TodoWrite), Todo, ToolCall(Bash).
        match chat.cells[0].cell() {
            ChatCell::ToolCall(block) => assert_eq!(block.tool_name, "TodoWrite"),
            other => panic!("Expected TodoWrite ToolCall, got {other:?}"),
        }
        assert!(
            matches!(chat.cells[1].cell(), ChatCell::Todo(_)),
            "Todo cell must be anchored directly after its ToolCall"
        );
        match chat.cells[2].cell() {
            ChatCell::ToolCall(block) => {
                assert_eq!(block.tool_name, "Bash");
                assert!(block.result.is_some(), "Bash result must still be set");
            }
            other => panic!("Expected Bash ToolCall, got {other:?}"),
        }
    }

    #[test]
    fn test_replay_multiple_todos_out_of_order() {
        // Two TodoWrites + one Bash, results persisted in reverse completion
        // order — each todo list must land under its own ToolCall cell.
        let mut chat = ChatView::new();
        let todo_args = |task: &str| json!({"todos": [{"content": task, "status": "pending"}]});
        let messages = vec![
            json!({
                "role": "assistant",
                "content": "",
                "tool_calls": [
                    {"id": "tc_todo1", "name": "TodoWrite", "arguments": todo_args("first")},
                    {"id": "tc_bash", "name": "Bash", "arguments": {"command": "ls"}},
                    {"id": "tc_todo2", "name": "TodoWrite", "arguments": todo_args("second")}
                ]
            }),
            json!({"role": "tool", "tool_call_id": "tc_todo2", "content": "ok"}),
            json!({"role": "tool", "tool_call_id": "tc_bash", "content": "ok"}),
            json!({"role": "tool", "tool_call_id": "tc_todo1", "content": "ok"}),
        ];
        replay_messages(&mut chat, &messages, &mut AskAnchors::default());

        // Order: TC(todo1), Todo1, TC(bash), TC(todo2), Todo2.
        assert_eq!(chat.len(), 5);
        let names: Vec<String> = chat
            .cells
            .iter()
            .map(|c| match c.cell() {
                ChatCell::ToolCall(b) => format!("TC({})", b.tool_name),
                ChatCell::Todo(_) => "Todo".to_string(),
                _ => "?".to_string(),
            })
            .collect();
        assert_eq!(
            names,
            vec!["TC(TodoWrite)", "Todo", "TC(Bash)", "TC(TodoWrite)", "Todo"]
        );
    }

    // ── replay_events：事件重放（diff 锚定）─────────────

    #[test]
    fn test_replay_events_anchors_diff_to_tool_call() {
        // Message pass builds the ToolCall cell; the event pass anchors the
        // diff directly after it — resume restores the diff view.
        let mut chat = ChatView::new();
        let messages = vec![json!({
            "role": "assistant",
            "content": "",
            "tool_calls": [{
                "id": "tc-edit",
                "name": "Edit",
                "arguments": {"path": "main.rs"}
            }]
        })];
        let events = vec![json!({
            "role": "event",
            "type": "diff_content", "old_start_line": 1, "new_start_line": 1,
            "created_at": "2026-01-01T00:00:00", "request_id": "req-fixture",
            "path": "main.rs",
            "old_text": "fn main() {}",
            "new_text": "fn main() { println!(\"hi\"); }",
            "tool_call_id": "tc-edit"
        })];
        replay_messages(&mut chat, &messages, &mut AskAnchors::default());
        replay_events(&mut chat, &events, &mut AskAnchors::default());

        assert_eq!(chat.len(), 2);
        assert!(
            matches!(chat.cells[0].cell(), ChatCell::ToolCall(_)),
            "ToolCall cell first"
        );
        assert!(
            matches!(chat.cells[1].cell(), ChatCell::Diff(_)),
            "Diff cell anchored directly after its ToolCall"
        );
    }

    #[test]
    fn test_replay_events_event_before_anchor_in_chain_order() {
        // Chain order places the diff BEFORE the assistant message (events are persisted during tool execution,
        // ahead of the turn commit). The two-pass replay (messages first, events second) makes the anchor exist by
        // the time the diff is applied — order-independent.
        let mut chat = ChatView::new();
        let messages = vec![json!({
            "role": "assistant",
            "content": "",
            "tool_calls": [{
                "id": "tc-write",
                "name": "Write",
                "arguments": {"path": "new.txt"}
            }]
        })];
        // Events list in chain order (diff first) — anchor still resolves.
        let events = vec![json!({
            "type": "diff_content", "old_start_line": 1, "new_start_line": 1,
            "created_at": "2026-01-01T00:00:00", "request_id": "req-fixture",
            "path": "new.txt",
            "old_text": null,
            "new_text": "hello",
            "tool_call_id": "tc-write"
        })];
        replay_messages(&mut chat, &messages, &mut AskAnchors::default());
        replay_events(&mut chat, &events, &mut AskAnchors::default());
        assert_eq!(chat.len(), 2);
        assert!(matches!(chat.cells[1].cell(), ChatCell::Diff(_)));
    }

    #[test]
    fn test_replay_events_unknown_anchor_falls_back_to_append() {
        // A diff whose ToolCall cell is gone (e.g. the assistant message was
        // truncated by max_tokens) appends instead of erroring — mirrors the
        // live DiffContent handler's fallback.
        let mut chat = ChatView::new();
        let messages = vec![json!({"role": "user", "content": "hi"})];
        let events = vec![json!({
            "type": "diff_content", "old_start_line": 1, "new_start_line": 1,
            "created_at": "2026-01-01T00:00:00", "request_id": "req-fixture",
            "path": "gone.rs",
            "old_text": null,
            "new_text": "content",
            "tool_call_id": "tc-unknown"
        })];
        replay_messages(&mut chat, &messages, &mut AskAnchors::default());
        replay_events(&mut chat, &events, &mut AskAnchors::default());
        assert_eq!(chat.len(), 2);
        assert!(matches!(chat.cells[1].cell(), ChatCell::Diff(_)));
    }

    #[test]
    fn test_replay_events_capability_dispatch_skips_unrenderable() {
        // Capability dispatch (NOT a policy whitelist): a type with no renderer here is skipped for forward
        // tolerance. The backend already filters the chain down to fact events, so twins never reach replay;
        // this asserts the frontend keeps no "twin must not render" policy of its own.
        let mut chat = ChatView::new();
        let messages = vec![json!({"role": "user", "content": "hi"})];
        let events = vec![
            json!({
                "type": "tool_call_result", "tool_media": [],
                "created_at": "2026-01-01T00:00:00", "request_id": "req-fixture",
                "tool_call_id": "tc-1",
                "tool_result": "ok"
            }),
            json!({"type": "from_the_future", "anything": true}),
        ];
        replay_messages(&mut chat, &messages, &mut AskAnchors::default());
        let asks = replay_events(&mut chat, &events, &mut AskAnchors::default());
        assert_eq!(chat.len(), 1, "types without a renderer are skipped");
        assert!(asks.is_empty());
    }

    #[test]
    fn test_replay_events_malformed_node_does_not_break_batch() {
        // A known type with a malformed payload (missing `new_text`) and a
        // `{}` payload are skipped individually; the valid node still renders.
        let mut chat = ChatView::new();
        let messages = vec![json!({
            "role": "assistant",
            "content": "",
            "tool_calls": [{"id": "tc-edit", "name": "Edit", "arguments": {"path": "main.rs"}}]
        })];
        let events = vec![
            json!({"type": "diff_content", "old_start_line": 1, "new_start_line": 1,
                   "path": "main.rs", "created_at": "2026-01-01T00:00:00",
                   "request_id": "req-fixture"}),
            json!({}),
            json!({
                "type": "diff_content", "old_start_line": 1, "new_start_line": 1,
                "created_at": "2026-01-01T00:00:00", "request_id": "req-fixture",
                "path": "main.rs",
                "old_text": null,
                "new_text": "fn main() {}",
                "tool_call_id": "tc-edit"
            }),
        ];
        replay_messages(&mut chat, &messages, &mut AskAnchors::default());
        replay_events(&mut chat, &events, &mut AskAnchors::default());
        assert_eq!(chat.len(), 2);
        assert!(matches!(chat.cells[1].cell(), ChatCell::Diff(_)));
    }

    #[test]
    fn test_replay_events_require_wire_meta() {
        // Chain records always carry the event meta (created_at / request_id).
        // A payload-only record is not a WireEvent and must be skipped.
        let mut chat = ChatView::new();
        let mut events = vec![json!({
            "type": "ask",
            "created_at": "2026-01-01T00:00:00", "request_id": "req-fixture",
            "tool_call_id": "ask-meta",
            "questions": [{
                "id": "q1",
                "question": "proceed?",
                "options": [{"label": "y"}, {"label": "n"}],
            }],
        })];
        let asks = replay_events(&mut chat, &events, &mut AskAnchors::default());
        assert_eq!(chat.len(), 1);
        assert_eq!(asks.len(), 1);
        assert_eq!(asks[0].tool_call_id, "ask-meta");
        assert_eq!(asks[0].questions[0].options.len(), 2);

        events[0].as_object_mut().unwrap().remove("request_id");
        let mut chat = ChatView::new();
        let asks = replay_events(&mut chat, &events, &mut AskAnchors::default());
        assert_eq!(chat.len(), 0, "payload-only records no longer decode");
        assert_eq!(asks.len(), 0);
    }

    #[test]
    fn test_replay_events_ask_and_diff_coexist_in_chain_order() {
        // Mixed fact events render in chain order: a diff anchors to its
        // ToolCall, an ask appends — no policy ordering between types.
        let mut chat = ChatView::new();
        let messages = vec![json!({
            "role": "assistant", "content": "",
            "tool_calls": [{"id": "tc-e", "name": "Edit", "arguments": {"path": "f"}}],
        })];
        let events = vec![
            json!({
                "type": "diff_content", "old_start_line": 1, "new_start_line": 1, "path": "f", "old_text": null,
                "created_at": "2026-01-01T00:00:00", "request_id": "req-fixture",
                "new_text": "x", "tool_call_id": "tc-e",
            }),
            json!({
                "type": "ask", "tool_call_id": "ask-1",
                "created_at": "2026-01-01T00:00:00", "request_id": "req-fixture",
                "questions": [{"id": "q1", "question": "continue?"}],
            }),
        ];
        replay_messages(&mut chat, &messages, &mut AskAnchors::default());
        let asks = replay_events(&mut chat, &events, &mut AskAnchors::default());
        // Order: ToolCall, Diff (anchored), Ask.
        assert!(matches!(chat.cells[0].cell(), ChatCell::ToolCall(_)));
        assert!(matches!(chat.cells[1].cell(), ChatCell::Diff(_)));
        assert!(matches!(chat.cells[2].cell(), ChatCell::Ask(_)));
        assert_eq!(asks.len(), 1);
    }

    #[test]
    fn test_replay_events_multiple_diffs_keep_anchor_order() {
        let mut chat = ChatView::new();
        let messages = vec![json!({
            "role": "assistant",
            "content": "",
            "tool_calls": [
                {"id": "tc-a", "name": "Edit", "arguments": {"path": "a"}},
                {"id": "tc-b", "name": "Edit", "arguments": {"path": "b"}}
            ]
        })];
        let events = vec![
            json!({
                "type": "diff_content", "old_start_line": 1, "new_start_line": 1,
                "created_at": "2026-01-01T00:00:00", "request_id": "req-fixture",
                "path": "b", "old_text": null, "new_text": "B",
                "tool_call_id": "tc-b"
            }),
            json!({
                "type": "diff_content", "old_start_line": 1, "new_start_line": 1,
                "created_at": "2026-01-01T00:00:00", "request_id": "req-fixture",
                "path": "a", "old_text": null, "new_text": "A",
                "tool_call_id": "tc-a"
            }),
        ];
        replay_messages(&mut chat, &messages, &mut AskAnchors::default());
        replay_events(&mut chat, &events, &mut AskAnchors::default());

        // Order: TC(a), Diff(a), TC(b), Diff(b) — each diff under its own
        // ToolCall regardless of event arrival order.
        let kinds: Vec<String> = chat
            .cells
            .iter()
            .map(|c| match c.cell() {
                ChatCell::ToolCall(b) => format!(
                    "TC({})",
                    b.tool_args
                        .get("path")
                        .and_then(|v| v.as_str())
                        .unwrap_or("?")
                ),
                ChatCell::Diff(d) => format!("Diff({})", d.path),
                _ => "?".to_string(),
            })
            .collect();
        assert_eq!(kinds, vec!["TC(a)", "Diff(a)", "TC(b)", "Diff(b)"]);
    }

    // ── windowed payloads (diff-payload-window) ─────────────

    /// A windowed payload keeps its absolute line numbers through replay:
    /// the gutter starts at `old_start_line` / `new_start_line` and the `@@`
    /// header uses them (frontend renders what the backend sent, verbatim).
    #[test]
    fn test_replay_events_windowed_diff_renders_absolute_lines() {
        let mut chat = ChatView::new();
        let messages = vec![json!({
            "role": "assistant",
            "content": "",
            "tool_calls": [{"id": "tc-edit", "name": "Edit", "arguments": {"path": "main.rs"}}]
        })];
        let events = vec![json!({
            "type": "diff_content", "old_start_line": 1, "new_start_line": 1,
            "created_at": "2026-01-01T00:00:00", "request_id": "req-fixture",
            "path": "main.rs",
            "old_text": "line 7\nline 8\nline 9\nline 10\nline 11\nline 12\nline 13",
            "new_text": "line 7\nline 8\nline 9\nLINE TEN\nline 11\nline 12\nline 13",
            "old_start_line": 7,
            "new_start_line": 7,
            "tool_call_id": "tc-edit"
        })];
        replay_messages(&mut chat, &messages, &mut AskAnchors::default());
        replay_events(&mut chat, &events, &mut AskAnchors::default());

        let ChatCell::Diff(diff) = chat.cells[1].cell() else {
            panic!("expected a Diff cell, got {:?}", chat.cells[1].cell());
        };
        let text: String = diff
            .to_lines(&crate::config::ThemePalette::default(), 80)
            .iter()
            .map(|l| l.to_string())
            .collect::<Vec<_>>()
            .join("\n");

        assert!(text.contains("@@ -7,7 +7,7 @@"), "{text}");
        assert!(text.contains("    7   7 │   line 7"), "{text}");
        assert!(text.contains("   10     │ - line 10"), "{text}");
        assert!(text.contains("       10 │ + LINE TEN"), "{text}");
        assert!(text.contains("   13  13 │   line 13"), "{text}");
    }

    /// A windowed payload without start lines (pre-windowing session) still
    /// renders — as a window starting at line 1.
    #[test]
    fn test_replay_events_payload_without_start_lines_defaults_to_one() {
        let mut chat = ChatView::new();
        let messages = vec![json!({
            "role": "assistant",
            "content": "",
            "tool_calls": [{"id": "tc-edit", "name": "Edit", "arguments": {"path": "main.rs"}}]
        })];
        let events = vec![json!({
            "type": "diff_content", "old_start_line": 1, "new_start_line": 1,
            "created_at": "2026-01-01T00:00:00", "request_id": "req-fixture",
            "path": "main.rs",
            "old_text": "fn old() {}",
            "new_text": "fn new() {}",
            "tool_call_id": "tc-edit"
        })];
        replay_messages(&mut chat, &messages, &mut AskAnchors::default());
        replay_events(&mut chat, &events, &mut AskAnchors::default());

        let ChatCell::Diff(diff) = chat.cells[1].cell() else {
            panic!("expected a Diff cell");
        };
        assert_eq!(diff.old_start_line, 1);
        assert_eq!(diff.new_start_line, 1);
        let text: String = diff
            .to_lines(&crate::config::ThemePalette::default(), 80)
            .iter()
            .map(|l| l.to_string())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text.contains("@@ -1,1 +1,1 @@"), "{text}");
    }

    /// `replace_all` produces several events with the SAME tool_call_id; the
    /// anchored insert must keep them in event order (each lands after the
    /// previous diff sibling), so resume shows the same order as live.
    #[test]
    fn test_replay_events_replace_all_windows_keep_order_under_one_anchor() {
        let mut chat = ChatView::new();
        let messages = vec![json!({
            "role": "assistant",
            "content": "",
            "tool_calls": [{"id": "tc-all", "name": "Edit", "arguments": {"path": "f.txt"}}]
        })];
        let events: Vec<serde_json::Value> = (0..3)
            .map(|i| {
                json!({
                    "type": "diff_content", "old_start_line": 1, "new_start_line": 1,
                    "created_at": "2026-01-01T00:00:00", "request_id": "req-fixture",
                    "path": "f.txt",
                    "old_text": format!("old {i}"),
                    "new_text": format!("NEW {i}"),
                    "old_start_line": 10 + i,
                    "new_start_line": 10 + i,
                    "tool_call_id": "tc-all"
                })
            })
            .collect();
        replay_messages(&mut chat, &messages, &mut AskAnchors::default());
        replay_events(&mut chat, &events, &mut AskAnchors::default());

        // TC, then the three windows in emission order.
        assert_eq!(chat.len(), 4);
        let window_ids: Vec<usize> = chat
            .cells
            .iter()
            .filter_map(|c| match c.cell() {
                ChatCell::Diff(d) => Some(d.old_start_line),
                _ => None,
            })
            .collect();
        assert_eq!(window_ids, vec![10, 11, 12]);
    }
}
