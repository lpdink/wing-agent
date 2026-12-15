//! The chat view's content unit: [`ChatCell`] and its rendering.
//!
//! A cell owns **what it looks like** (its `to_lines` / `render_lines` output)
//! and nothing else: no scroll state, no viewport geometry, no frame state.
//! Height and line caching live one layer up, in
//! [`CachedCell`](crate::ui::cached_cell::CachedCell). A cell may wrap inside
//! its own output (DiffView hangs an over-wide row's continuation under its
//! gutter); what stays the widget's job (`super::viewport`) is the layout's
//! `Paragraph` wrap for whatever a cell leaves over-wide, and the screen-row
//! arithmetic that follows from it.
//!
//! [`PendingMessage`] lives here too: it is the cell wrapper of a
//! sent-but-not-yet-accepted user message, i.e. another content state, not a
//! viewport concern.

use std::sync::Arc;

use ratatui::style::Modifier;
use ratatui::style::Style;
use ratatui::text::Line;
use ratatui::text::Span;

use crate::config::ThemePalette;
use crate::render::markdown::ComposedLines;
use crate::render::markdown::ImageOpts;
use crate::render::markdown::Profile;
use crate::render::markdown::RenderOpts;
use crate::render::markdown::compose_lines;
use crate::render::markdown::links::CELL_PREFIX_WIDTH;
use crate::render::markdown::render_markdown_lines_with;
use crate::render::renderable::CellContext;
use crate::shared::panels::picker::ModelPanel;
use crate::ui::cached_cell::CachedCell;
use crate::ui::cells::ask_msg::AskMessage;
use crate::ui::cells::diff_view::DiffView;
use crate::ui::cells::model_picker::model_picker_lines;
use crate::ui::cells::notice::NoticeLevel;
use crate::ui::cells::notice::notice_lines;
use crate::ui::cells::thinking::ThinkingBlock;
use crate::ui::cells::todo_msg::TodoMessage;
use crate::ui::cells::tool_call::ToolCallBlock;
use crate::ui::chat_view::media;
use crate::ui::chat_view::media::UserMessageBody;

/// `/find` 写的通知行以它开头。
///
/// **这是哨兵约定**：以 `Find ` 开头的 `SystemMessage` 一律视为 `/find` 的通知、
/// 不进搜索面（今天库里没有别的以 `Find ` 开头的系统消息；将来要是有别的，是改
/// 哨兵、不是放宽判据）。判据按**内容**、不按格的下标 —— 中段插入 / 删除会让下标
/// 漂，内容不会。
pub(crate) const FIND_NOTICE_PREFIX: &str = "Find ";

/// A single cell in the chat view.
///
/// `large_enum_variant` 被显式放行：`ToolCallBlock`（352 B）比第二大的 `DiffView`
/// （128 B）大 200 B 以上，而两个尺寸都不由本文件决定。触发点与 `wing acp` 引入的
/// `agent-client-protocol` 依赖有关——它开启 `serde_json/preserve_order`，Cargo
/// 的特性合并会把该特性并到本 crate 的 `serde_json` 上，`serde_json::Value`
/// （`IndexMap` 化）随之**从 32 B 变成 72 B（+40 B，实测）**，把原本压在线下的差值
/// 顶过了阈值。装箱整个 `ToolCall` 变体是另一条路，但那要改掉所有构造点；这里的放行
/// 只为把 lint 恢复到引入 ACP 依赖之前的基线。
#[derive(Debug, Clone)]
#[allow(clippy::large_enum_variant)]
pub enum ChatCell {
    /// User message: text plus the pictures it carries (`media`), rendered as an anchor
    /// block per picture when the terminal can draw them (see `media`).
    UserMessage(UserMessageBody),
    /// User input awaiting commitment, rendered dimmed below the transcript.
    PendingUserMessage(UserMessageBody),
    /// User message discarded by an interrupt before reaching the model —
    /// dimmed + struck through to signal "never sent".
    DiscardedUserMessage(UserMessageBody),
    /// Assistant text (may be accumulated from streaming TextEvents).
    AssistantMessage(String),
    /// System message.
    SystemMessage(String),
    /// Warning message — a `notice` event rendered as a yellow system
    /// message. Unlike `ErrorMessage` it does **not** imply the turn ended.
    WarningMessage(String),
    /// Error message.
    ErrorMessage(String),
    /// Reasoning/thinking block — 标题行（折叠时是全部可见内容、展开时是
    /// disclosure 头）+ 正文（按展开态）；由 `rendering.thinking` 的默认 +
    /// Ctrl+O 的全局覆盖解析。
    Thinking(ThinkingBlock),
    /// Tool invocation + result.
    ToolCall(ToolCallBlock),
    /// File diff view.
    Diff(DiffView),
    /// Todo list.
    Todo(TodoMessage),
    /// Agent question.
    Ask(AskMessage),
    /// `/model` picker (transient — removed when applied or closed).
    ModelPicker(ModelPanel),
    /// ReAct loop separator.
    Separator,
}

impl ChatCell {
    /// 用户消息气泡（正常 / 排队 / 被丢弃）：文本画在带内缩的文本区里、背景整块填充，
    /// 因此不走 blit 快路（理由见 [`CachedCell::is_prewrapped`]）。
    pub(crate) fn is_user_bubble(&self) -> bool {
        matches!(
            self,
            Self::UserMessage(_) | Self::PendingUserMessage(_) | Self::DiscardedUserMessage(_)
        )
    }

    /// Render this cell with per-line markdown links and image anchors.
    pub fn render_lines(&self, width: u16, ctx: &CellContext<'_>) -> ComposedLines {
        let palette = ctx.palette;
        match self {
            Self::UserMessage(body) => {
                let style = Style::default().bg(palette.surface).fg(palette.text);
                let label = Style::default().fg(palette.dim);
                media::render_body(body, style, label, width, ctx.images, true)
            }
            Self::PendingUserMessage(body) => {
                let style = Style::default().bg(palette.surface).fg(palette.dim);
                let label = Style::default().fg(palette.dim);
                media::render_body(body, style, label, width, ctx.images, true)
            }
            Self::DiscardedUserMessage(body) => {
                let style = Style::default()
                    .bg(palette.surface)
                    .fg(palette.dim)
                    .add_modifier(Modifier::CROSSED_OUT);
                let label = Style::default().fg(palette.dim);
                // Image pixels cannot show the strikethrough of a discarded attachment.
                media::render_body(body, style, label, width, ctx.images, false)
            }
            Self::AssistantMessage(text) => {
                assistant_message_lines(text, width, palette, ctx.images)
            }
            Self::Thinking(block) => block.render_lines(
                palette,
                ctx.thinking_mode,
                ctx.thinking_expanded,
                width,
                ctx.images,
            ),
            Self::SystemMessage(text) => {
                ComposedLines::plain(notice_lines(text, NoticeLevel::Info, width, palette))
            }
            Self::WarningMessage(text) => {
                ComposedLines::plain(notice_lines(text, NoticeLevel::Warning, width, palette))
            }
            Self::ErrorMessage(text) => {
                ComposedLines::plain(notice_lines(text, NoticeLevel::Error, width, palette))
            }
            Self::ToolCall(block) => {
                ComposedLines::plain(block.to_lines(palette, ctx.layout.tool_output_max))
            }
            Self::Diff(view) => ComposedLines::plain(view.to_lines(palette, width)),
            Self::Todo(msg) => ComposedLines::plain(msg.to_lines(palette)),
            Self::Ask(msg) => ComposedLines::plain(msg.to_lines(palette, width)),
            Self::ModelPicker(panel) => {
                ComposedLines::plain(model_picker_lines(panel, width, palette))
            }
            Self::Separator => {
                let sep = "─".repeat(width as usize);
                ComposedLines::plain(vec![Line::from(Span::styled(
                    sep,
                    Style::default().fg(palette.dim),
                ))])
            }
        }
    }

    /// 这一格里**人读得到的文本**，一段一段追加进 `out`（段之间用 `\n` 隔开）。
    ///
    /// `/find` 的搜索面：一格一次遍历、`out` 由调用方复用（零 per-cell 分配）。
    /// 跳过的是没有文本语义的装饰格（`Separator` / `ModelPicker`）、草稿
    /// （`PendingUserMessage`：它在 `pending` 这个平行结构里、不在 `cells` 里，
    /// 没有 cell 下标可跳），以及 `/find` 自己写的通知（`FIND_NOTICE_PREFIX` 哨兵）。
    ///
    /// `ToolCall` 拼的是 `tool_name` + `tool_args` 里的**字符串叶子** + `result`：
    /// 命令行原文和路径都在 args 里（搜 `git commit`、`p-32-find.md` 靠它）；不拼
    /// `serde_json::to_string` 的整串（会带进 `","command":"` 这类语法噪声），也不拼
    /// `args_buffer`（那只是流式半成品，定稿后已被 `set_final_args` 清空）。
    pub fn searchable_into(&self, out: &mut String) {
        fn push(out: &mut String, text: &str) {
            if text.is_empty() {
                return;
            }
            if !out.is_empty() && !out.ends_with('\n') {
                out.push('\n');
            }
            out.push_str(text);
        }
        /// `Value` 里的字符串叶子：不拼 key、不拼数字 / 布尔（那些不是用户要找的词）。
        fn push_string_leaves(out: &mut String, value: &serde_json::Value) {
            match value {
                serde_json::Value::String(text) => push(out, text),
                serde_json::Value::Array(items) => {
                    for item in items {
                        push_string_leaves(out, item);
                    }
                }
                serde_json::Value::Object(entries) => {
                    for value in entries.values() {
                        push_string_leaves(out, value);
                    }
                }
                _ => {}
            }
        }

        match self {
            Self::UserMessage(body) | Self::DiscardedUserMessage(body) => {
                push(out, &body.text);
                // 附件名是用户会找的词（`Option<String>`，没名字就没有可搜的）。
                for media in &body.media {
                    if let Some(name) = &media.name {
                        push(out, name);
                    }
                }
            }
            Self::AssistantMessage(text)
            | Self::WarningMessage(text)
            | Self::ErrorMessage(text) => push(out, text),
            Self::SystemMessage(text) => {
                if !text.starts_with(FIND_NOTICE_PREFIX) {
                    push(out, text);
                }
            }
            Self::Thinking(block) => push(out, &block.content),
            Self::ToolCall(block) => {
                push(out, &block.tool_name);
                push_string_leaves(out, &block.tool_args);
                if let Some(result) = &block.result {
                    push(out, result);
                }
            }
            Self::Diff(view) => {
                push(out, &view.path);
                if let Some(old) = &view.old_text {
                    push(out, old);
                }
                push(out, &view.new_text);
            }
            Self::Todo(message) => {
                for item in &message.items {
                    push(out, &item.content);
                }
            }
            Self::Ask(message) => {
                for question in &message.panel.questions {
                    push(out, &question.question);
                    push(out, &question.header);
                    for option in &question.options {
                        push(out, &option.label);
                        push(out, &option.description);
                    }
                }
                if let Some(answer) = &message.panel.answer {
                    push(out, answer);
                }
            }
            Self::PendingUserMessage(_) | Self::ModelPicker(_) | Self::Separator => {}
        }
    }

    /// 通知行里「这一格是什么」的那一段（`#482 assistant`）。
    ///
    /// 静态的几类借出字面量（`Borrowed`）；`ToolCall` 要带工具名、是动态的，所以
    /// 回 `Owned(format!("tool:{name}"))`。
    pub fn notice_kind(&self) -> std::borrow::Cow<'_, str> {
        use std::borrow::Cow;
        match self {
            Self::UserMessage(_) => Cow::Borrowed("user"),
            Self::PendingUserMessage(_) => Cow::Borrowed("pending"),
            Self::DiscardedUserMessage(_) => Cow::Borrowed("discarded"),
            Self::AssistantMessage(_) => Cow::Borrowed("assistant"),
            Self::SystemMessage(_) => Cow::Borrowed("system"),
            Self::WarningMessage(_) => Cow::Borrowed("warning"),
            Self::ErrorMessage(_) => Cow::Borrowed("error"),
            Self::Thinking(_) => Cow::Borrowed("thinking"),
            Self::ToolCall(block) => Cow::Owned(format!("tool:{}", block.tool_name)),
            Self::Diff(_) => Cow::Borrowed("diff"),
            Self::Todo(_) => Cow::Borrowed("todo"),
            Self::Ask(_) => Cow::Borrowed("ask"),
            Self::ModelPicker(_) => Cow::Borrowed("model"),
            Self::Separator => Cow::Borrowed("separator"),
        }
    }

    /// Render this cell to lines, width-aware for full-width elements.
    pub fn to_lines(&self, width: u16, ctx: &CellContext<'_>) -> Vec<Line<'static>> {
        self.render_lines(width, ctx).into_lines()
    }
}

/// Assistant message lines: markdown prefixed with `⦁ ` / `  `, plus the link
/// spans of every rendered line (shifted by the 2-column prefix).
///
/// Reserves 2 columns for the prefix so tables balance to fit and downstream
/// wrapping never breaks a row. `images` are the frame's image options: the
/// anchor rows a standalone picture reserves are laid out here, with the same
/// options the streaming engine holds (see `CachedCell::set_image_opts`).
fn assistant_message_lines(
    text: &str,
    width: u16,
    palette: &ThemePalette,
    images: &ImageOpts,
) -> ComposedLines {
    let md_width = Some(width.saturating_sub(2));
    let md_lines = render_markdown_lines_with(
        text,
        md_width,
        palette,
        // The math mode travels with the palette (L1) and the image options
        // with the frame (L4) — the content cell honours both.
        RenderOpts::new(Profile::Content, true)
            .with_math(palette.math_mode)
            .with_images(images),
    );
    // The agent's voice marker: the brand hue, so a turn's start is findable
    // in a scrollback of neutral text.
    let bullet_style = Style::default().fg(palette.accent);
    let mut composed = compose_lines(
        &md_lines,
        CELL_PREFIX_WIDTH,
        |i| {
            if i == 0 {
                Span::styled("⦁ ", bullet_style)
            } else {
                Span::raw("  ")
            }
        },
        |_kind, style| style,
    );
    composed.push_blank();
    composed
}

/// A pending bubble, identified by the originating client request.
pub struct PendingMessage {
    pub request_id: String,
    /// Only optimistic local entries carry an original for draft recovery.
    pub(crate) submission: Option<Arc<Submission>>,
    pub(crate) cell: CachedCell,
}

impl PendingMessage {
    pub(super) fn queued(request_id: String, body: UserMessageBody) -> Self {
        Self {
            request_id,
            submission: None,
            cell: CachedCell::new(ChatCell::PendingUserMessage(body)),
        }
    }
}

/// 一次提交的产物（`SubmitPayload` 去掉展示那一半后的**原件**）：正文 + 图片。
///
/// 正文是消息文本本身（图片 chip 不贡献字符）；图片按提交顺序。显示文本由
/// [`crate::ui::chat_view::media`] 现拼（正文 + 每张图一行标签），两者分开存是因为
/// 回填草稿时标签行**不能再进正文**（chip 会自己重建标签）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Submission {
    pub content: String,
    pub images: Vec<crate::util::image_compress::CompressedImage>,
    /// 上传之后会就绪的媒体引用（本机按内容寻址预测，与 `images` 同序同长）。
    ///
    /// 预测而不是等回执，是为了让 pending 气泡**立刻**有图（字节就在 `images` 里）：
    /// 端点的 id 恒为字节的 sha256，所以预测与响应逐字节一致（`protocol::media`）。
    /// 回填草稿只读 `content` / `images`，这些引用不参与。
    ///
    /// 私有：唯一合法的来源是 [`Submission::new`]（派生自 `images`，两者等长）——
    /// 绕过它构造出「有图无引用」会让气泡静默丢掉图。
    media: Vec<crate::protocol::MediaRef>,
}

impl Submission {
    /// 一份纯文本产物（没有图片的提交）。
    pub fn text(content: impl Into<String>) -> Self {
        Self {
            content: content.into(),
            images: Vec::new(),
            media: Vec::new(),
        }
    }

    /// 正文 + 图片的提交产物：媒体引用按内容寻址预测（见 [`Submission::media`]）。
    pub fn new(
        content: impl Into<String>,
        images: Vec<crate::util::image_compress::CompressedImage>,
    ) -> Self {
        let media = images.iter().map(media::predicted_media).collect();
        Self {
            content: content.into(),
            images,
            media,
        }
    }

    /// 这条消息的媒体引用（与 [`Submission::images`] 同序同长）。
    pub fn media(&self) -> &[crate::protocol::MediaRef] {
        &self.media
    }

    /// 这条消息在气泡里的内容（正文 + 图片引用）。
    pub fn body(&self) -> UserMessageBody {
        UserMessageBody::new(self.content.clone(), self.media.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::super::test_support::{make_ctx, test_ctx};
    use super::*;

    /// 这一格的可搜文本（`searchable_into` 的输出）。
    fn searchable(cell: &ChatCell) -> String {
        let mut out = String::new();
        cell.searchable_into(&mut out);
        out
    }

    fn media_named(name: Option<&str>) -> crate::protocol::MediaRef {
        crate::protocol::MediaRef {
            id: "m".into(),
            mime: "image/png".into(),
            bytes: 1,
            width: 1,
            height: 1,
            name: name.map(str::to_string),
        }
    }

    /// `/find` 的搜索面：每类内容格拼进 `out` 的段（`ToolCall` 的 args 字符串叶子、
    /// `Diff` 的 path / 两侧正文、`Ask` 的 question + options + answer …）。
    #[test]
    fn searchable_into_collects_the_text_of_every_content_cell() {
        use crate::protocol::AskEndState;
        use crate::protocol::AskOption;
        use crate::protocol::AskQuestion;
        use crate::shared::panels::ask::AskPanel;
        use crate::ui::cells::todo_msg::TodoItem;
        use crate::ui::chat_view::media::UserMessageBody;

        let body = UserMessageBody::new("hello text", vec![media_named(Some("shot.png"))]);
        assert_eq!(
            searchable(&ChatCell::UserMessage(body.clone())),
            "hello text\nshot.png"
        );
        // 附件没有名字时只拼正文。
        let unnamed = UserMessageBody::new("only text", vec![media_named(None)]);
        assert_eq!(searchable(&ChatCell::UserMessage(unnamed)), "only text");
        assert_eq!(
            searchable(&ChatCell::DiscardedUserMessage(body)),
            "hello text\nshot.png"
        );

        assert_eq!(
            searchable(&ChatCell::AssistantMessage("reply".into())),
            "reply"
        );
        assert_eq!(
            searchable(&ChatCell::SystemMessage("system note".into())),
            "system note"
        );
        assert_eq!(
            searchable(&ChatCell::WarningMessage("careful".into())),
            "careful"
        );
        assert_eq!(searchable(&ChatCell::ErrorMessage("boom".into())), "boom");

        let mut thinking = ThinkingBlock::new();
        thinking.content = "reasoning".into();
        assert_eq!(searchable(&ChatCell::Thinking(thinking)), "reasoning");

        // ToolCall: 工具名 + args 里的字符串叶子（不拼 key / 数字）+ result。
        let mut tool = ToolCallBlock::new(
            "Bash".into(),
            serde_json::json!({"command": "git commit -m x", "timeout": 30, "nested": ["a", 7]}),
            "tc-1".into(),
        );
        tool.result = Some("done".into());
        assert_eq!(
            searchable(&ChatCell::ToolCall(tool)),
            "Bash\ngit commit -m x\na\ndone",
            "tool args contribute only their string leaves"
        );

        let diff = DiffView::new(
            "notes.md".into(),
            Some("old line".into()),
            "new line".into(),
            1,
            1,
        );
        assert_eq!(
            searchable(&ChatCell::Diff(diff)),
            "notes.md\nold line\nnew line"
        );
        // 新文件（没有 old_text）少一段。
        let added = DiffView::new("fresh.md".into(), None, "added".into(), 1, 1);
        assert_eq!(searchable(&ChatCell::Diff(added)), "fresh.md\nadded");

        let todo = TodoMessage::new(vec![TodoItem {
            content: "Check output".into(),
            status: "done".into(),
            active_form: Some("Checking".into()),
        }]);
        assert_eq!(searchable(&ChatCell::Todo(todo)), "Check output");

        let mut panel = AskPanel::new(
            "ask-1".into(),
            vec![AskQuestion {
                id: "q".into(),
                header: "Header".into(),
                question: "Proceed?".into(),
                multi_select: false,
                options: vec![AskOption {
                    label: "Yes".into(),
                    description: "go ahead".into(),
                }],
            }],
        );
        panel.settle(AskEndState::Answered, Some("Yes".into()));
        assert_eq!(
            searchable(&ChatCell::Ask(AskMessage::new(panel))),
            "Proceed?\nHeader\nYes\ngo ahead\nYes"
        );
        // 还没回答的卡片没有 answer 那一段。
        let open = AskPanel::new(
            "ask-2".into(),
            vec![AskQuestion {
                id: "q".into(),
                header: String::new(),
                question: "Open?".into(),
                multi_select: false,
                options: Vec::new(),
            }],
        );
        assert_eq!(searchable(&ChatCell::Ask(AskMessage::new(open))), "Open?");

        // 空段不落进 `out`（不留空行）。
        assert!(searchable(&ChatCell::AssistantMessage(String::new())).is_empty());
        // 草稿没有 cell 下标可跳；装饰格没有文本语义：都不进搜索面。
        assert!(searchable(&ChatCell::PendingUserMessage("draft".into())).is_empty());
        assert!(searchable(&ChatCell::Separator).is_empty());
    }

    /// `/find` 自己写的通知不进搜索面 —— 判据是**内容**（哨兵前缀），不是会漂的下标。
    #[test]
    fn find_notices_are_excluded_from_the_search_surface() {
        assert!("Find 1/2 · #3 assistant · hit".starts_with(FIND_NOTICE_PREFIX));
        assert!(
            searchable(&ChatCell::SystemMessage(
                "Find 1/2 · #3 assistant · hit".into()
            ))
            .is_empty()
        );
        // 只是长得像的其它系统消息照搜不误。
        assert_eq!(
            searchable(&ChatCell::SystemMessage("Finding a needle".into())),
            "Finding a needle"
        );
    }

    /// 通知行里「这一格是什么」：静态类借字面量，`ToolCall` 带工具名。
    #[test]
    fn notice_kind_labels_the_cell_for_the_notice_line() {
        use crate::shared::panels::ask::AskPanel;
        use crate::shared::panels::picker::ModelPanel;
        use std::borrow::Cow;

        assert_eq!(ChatCell::UserMessage("u".into()).notice_kind(), "user");
        assert_eq!(
            ChatCell::PendingUserMessage("u".into()).notice_kind(),
            "pending"
        );
        assert_eq!(
            ChatCell::ModelPicker(ModelPanel::new(Vec::new(), None)).notice_kind(),
            "model"
        );
        assert_eq!(
            ChatCell::DiscardedUserMessage("u".into()).notice_kind(),
            "discarded"
        );
        assert_eq!(
            ChatCell::AssistantMessage("a".into()).notice_kind(),
            "assistant"
        );
        assert_eq!(ChatCell::SystemMessage("s".into()).notice_kind(), "system");
        assert_eq!(
            ChatCell::WarningMessage("w".into()).notice_kind(),
            "warning"
        );
        assert_eq!(ChatCell::ErrorMessage("e".into()).notice_kind(), "error");
        assert_eq!(
            ChatCell::Thinking(ThinkingBlock::new()).notice_kind(),
            "thinking"
        );
        assert_eq!(
            ChatCell::Diff(DiffView::new("p".into(), None, "n".into(), 1, 1)).notice_kind(),
            "diff"
        );
        assert_eq!(
            ChatCell::Todo(TodoMessage::new(Vec::new())).notice_kind(),
            "todo"
        );
        assert_eq!(
            ChatCell::Ask(AskMessage::new(AskPanel::new("ask".into(), Vec::new()))).notice_kind(),
            "ask"
        );
        assert_eq!(ChatCell::Separator.notice_kind(), "separator");
        // 工具名是动态的，只能 `Owned`。
        let tool = ChatCell::ToolCall(ToolCallBlock::new(
            "Bash".into(),
            serde_json::json!({}),
            "tc".into(),
        ));
        assert!(matches!(tool.notice_kind(), Cow::Owned(_)));
        assert_eq!(tool.notice_kind(), "tool:Bash");
    }

    #[test]
    fn test_user_message_height() {
        let cell = ChatCell::UserMessage("hello".into());
        let (p, l) = test_ctx();
        let ctx = make_ctx(&p, &l);
        let mut cached = crate::ui::cached_cell::CachedCell::new(cell);
        let h = cached.compute_height(80, &ctx);
        assert!(h > 0);
        // " hello \n\n" = 2 lines at any reasonable width
        assert!(h >= 2);
    }

    #[test]
    fn test_user_message_no_you_prefix() {
        let cell = ChatCell::UserMessage("hello world".into());
        let (p, l) = test_ctx();
        let ctx = make_ctx(&p, &l);
        let lines = cell.to_lines(80, &ctx);
        let text: String = lines
            .iter()
            .map(|l| l.to_string())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            !text.contains("⦁ You"),
            "should not contain '⦁ You': {text}"
        );
        assert!(
            text.contains("hello world"),
            "should contain message: {text}"
        );
    }

    #[test]
    fn test_user_message_state_lines_use_distinct_styles() {
        let (palette, layout) = test_ctx();
        let ctx = make_ctx(&palette, &layout);

        let normal = ChatCell::UserMessage("m".into()).to_lines(80, &ctx);
        let pending = ChatCell::PendingUserMessage("m".into()).to_lines(80, &ctx);
        let discarded = ChatCell::DiscardedUserMessage("m".into()).to_lines(80, &ctx);

        // Pending is dimmed; discarded is dimmed + struck through; normal is neither.
        let style_of = |lines: &Vec<Line<'static>>| lines[0].spans[0].style;
        assert_eq!(style_of(&pending).fg, Some(palette.dim));
        assert_eq!(style_of(&discarded).fg, Some(palette.dim));
        assert!(
            style_of(&discarded)
                .add_modifier
                .contains(Modifier::CROSSED_OUT)
        );
        assert!(
            !style_of(&pending)
                .add_modifier
                .contains(Modifier::CROSSED_OUT)
        );
        assert_eq!(style_of(&normal).fg, Some(palette.text));
    }

    #[test]
    fn plain_chat_cells_preserve_styled_lines_without_side_channels() {
        use crate::shared::panels::ask::AskPanel;
        use crate::ui::cells::todo_msg::TodoItem;

        let (palette, layout) = test_ctx();
        let ctx = make_ctx(&palette, &layout);
        let width = 32;
        let notice = |text: &'static str, color| {
            let style = Style::default().fg(color);
            vec![
                Line::from(vec![Span::styled("│ ", style), Span::styled(text, style)]),
                Line::from(""),
            ]
        };
        let diff = DiffView::new(
            "notes.md".into(),
            Some("old line\n".into()),
            "new line\n".into(),
            3,
            3,
        );
        let todo = TodoMessage::new(vec![TodoItem {
            content: "Check output".into(),
            status: "in_progress".into(),
            active_form: Some("Checking output".into()),
        }]);
        let ask = AskMessage::new(AskPanel::new(
            "ask-1".into(),
            vec![crate::protocol::AskQuestion {
                id: "notes".into(),
                header: String::new(),
                question: "Review the [notes](notes.md) before continuing?".into(),
                multi_select: false,
                options: vec![crate::protocol::AskOption {
                    label: "Continue".into(),
                    description: String::new(),
                }],
            }],
        ));
        let cases = [
            (
                "warning",
                ChatCell::WarningMessage("Retrying".into()),
                notice("Retrying", palette.warning),
            ),
            (
                "error",
                ChatCell::ErrorMessage("Request failed".into()),
                notice("Request failed", palette.danger),
            ),
            (
                "diff",
                ChatCell::Diff(diff.clone()),
                diff.to_lines(&palette, width),
            ),
            (
                "todo",
                ChatCell::Todo(todo.clone()),
                todo.to_lines(&palette),
            ),
            (
                "ask",
                ChatCell::Ask(ask.clone()),
                ask.to_lines(&palette, width),
            ),
            (
                "separator",
                ChatCell::Separator,
                vec![Line::from(Span::styled(
                    "─".repeat(width as usize),
                    Style::default().fg(palette.dim),
                ))],
            ),
        ];

        for (name, cell, expected) in cases {
            let (lines, links, images) = cell.render_lines(width, &ctx).into_parts();
            assert_eq!(lines, expected, "{name} lines");
            assert_eq!(links, vec![Vec::new(); lines.len()], "{name} links");
            assert_eq!(images, vec![Vec::new(); lines.len()], "{name} images");
        }
    }

    /// The assistant-message cell reads the math mode off the palette, like
    /// every other render path: `off` must leave the LaTeX source verbatim
    /// here too (the cell builds its own `RenderOpts`, so a hardcoded mode
    /// would silently diverge from the streaming engine and the thinking
    /// cell).
    #[test]
    fn test_assistant_message_follows_the_palette_math_mode() {
        use crate::config::rendering::MathMode;

        let (mut palette, layout) = test_ctx();
        let md = "energy is $E = m c^2$ here";
        let render = |palette: &ThemePalette| {
            let ctx = make_ctx(palette, &layout);
            ChatCell::AssistantMessage(md.into())
                .to_lines(80, &ctx)
                .iter()
                .map(|l| l.to_string())
                .collect::<Vec<_>>()
                .join("\n")
        };

        let on = render(&palette);
        assert!(on.contains("c²"), "math on renders the grid: {on}");
        assert!(!on.contains("$E = m c^2$"), "math on: {on}");

        palette.math_mode = MathMode::Off;
        let off = render(&palette);
        assert!(off.contains("$E = m c^2$"), "math off stays literal: {off}");
        assert!(!off.contains("c²"), "math off: {off}");
    }
}
