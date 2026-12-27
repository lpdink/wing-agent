//! `/btw` 的 dock 卡片：聊天带与输入卡之间的一条侧答案。
//!
//! 旁路**不是对话的一部分**：它不进 transcript，所以也不画成 chat cell，而是参与布局的一条
//! 带（把聊天往上推，不浮层遮挡）。形制借鉴 kimi-code：
//!
//! ```text
//! ╭─ BTW ─ Esc close ──────────────────────────╮
//! │ Q: why is the build broken?                │
//! │                                            │
//! │ The lockfile drifted …                     │
//! │ 1.20k tokens · 83.33% cached               │
//! ```
//!
//! 只画上 / 左 / 右三条边：卡片存在时输入卡上边框的两个角从 `╭`/`╮` 变成 `├`/`┤`
//! （`ui::input_area::chrome`），两块连成一个整体。高度随内容增长，上限约终端高度的 1/3；
//! 超出后默认对齐**尾部**（tail-follow）。指针在卡片上时滚轮（触摸板同路）在卡片窗口里滚
//! 正文（`app::mouse` 路由）：上滚钉住**顶行**（流式追加不漂移），滚回底边恢复 tail-follow。
//! **只有滚轮 / 触摸板这一条入口**：键盘不滚卡片（`PageUp` / `PageDown` 归聊天），也没有
//! 滚动条可拖 —— 所以标题提示点名的是手势本身（`wheel`），不写一句键盘做不到的话。
//! 标题恒为 `Esc close`（有卡片就先关卡，见 `app::modal` 的阶梯）。
//!
//! 状态与渲染同住一个类型（同 `ui::cells` 的惯例）：[`AsideCard`] 是卡片的样子与当前相，
//! 状态机（认领事件 / 转相 / 清空）在 `app::aside`。

use ratatui::buffer::{Buffer, CellWidth};
use ratatui::layout::Rect;
use ratatui::style::Style;
use ratatui::text::Line;
use ratatui::text::Span;

use crate::config::ThemePalette;
use crate::render::markdown::wrap::wrap_plain_text;
use crate::render::markdown::{MarkdownLine, SegmentKind, render_markdown_lines};
use crate::util::format;

/// 卡片比这更窄就不画：两条竖边加两格空气与一格正文，再窄只是一根竖线。
///
/// **同一个常量**是输入卡的（[`crate::ui::input_area::chrome::MIN_CARD_WIDTH`]）：
/// 两张卡按同一列退化，改一处不会让它们错位。版面的调用方也读它（不可绘的卡片不该
/// 占行），所以这里 `pub(crate)` 再导出一次。
pub(crate) use crate::ui::input_area::chrome::MIN_CARD_WIDTH;

/// 边框与正文字之间的空气（左右各一格）。
const PAD: u16 = 1;
/// `Q: ` 前缀（折行时续行用同样宽的空白缩进，问题的列因此对齐）。
const QUESTION_PREFIX: &str = "Q: ";
const QUESTION_INDENT: &str = "   ";
/// 等待态没有正文时的占位（thinking 预览优先于它）。
const WAITING: &str = "Waiting for answer…";

/// 卡片当前处在哪一相。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    /// 请求已受理，答案还在流。
    Running,
    /// 拿到权威全文（`aside_done` 或 HTTP 200）。
    Done,
    /// 失败可见（上游错误 / 空响应 / 被 interrupt 取消）。
    Failed,
}

/// 一张侧答案卡片：问题 / 答案 / 相 / 注脚 / 思考预览 / 滚动锚点。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AsideCard {
    /// 认领键：事件与 HTTP 回执按它归位（不匹配的一律忽略）。
    pub request_id: String,
    /// 用户原文（卡片第一行 `Q: …`）。
    pub question: String,
    /// 答案正文；[`Phase::Failed`] 时是给用户看的失败文案。
    pub answer: String,
    pub phase: Phase,
    /// 末尾那行 dim 注脚（`ignored … · … tokens · … cached`）。
    pub note: String,
    /// 等待态最多显示最近两行（`aside_done.reasoning_content`）。
    pub thinking: String,
    /// 正文顶行的**行号**；`None` = tail-follow（对齐末尾）。
    ///
    /// 只经 [`AsideCard::scroll_up`] / [`AsideCard::scroll_down`] /
    /// [`AsideCard::clamp_scroll`] 改：三个入口都把越过底边的锚点归一成 `None`，
    /// 所以「钉住」与「tail-follow」在同一个位置不会有两种状态。每帧 `draw` 还会经
    /// [`AsideCard::clamp_scroll`] 再夹一次（换内容 / 终端 resize 之后状态因此不会
    /// 留一个越界的值），而 `render` 读侧用 [`first_row`] 兜底。
    scroll_top: Option<usize>,
}

/// `aside_done` 与 HTTP 回执进卡片的那一组字段（事件与响应的交集）。
pub struct AsideOutcome<'a> {
    pub content: &'a str,
    pub thinking: Option<&'a str>,
    pub tools_ignored: &'a [String],
    pub prompt_tokens: i64,
    pub completion_tokens: i64,
    pub cached_tokens: i64,
}

impl AsideCard {
    /// 一次 `/btw` 的新卡片：问题已定，答案在等（从 tail-follow 开始）。
    pub fn new(request_id: impl Into<String>, question: impl Into<String>) -> Self {
        Self {
            request_id: request_id.into(),
            question: question.into(),
            answer: String::new(),
            phase: Phase::Running,
            note: String::new(),
            thinking: String::new(),
            scroll_top: None,
        }
    }

    /// `aside_delta` 的正文通道：只追加正文（观感面）。
    pub fn push_delta(&mut self, content: &str) {
        self.answer.push_str(content);
    }

    /// `aside_delta` 的 reasoning 通道：追加思考（等待态只显示最近两行非空行）。
    ///
    /// `aside_done.reasoning_content` 到达时覆盖它（终局是权威副本）。
    pub fn push_thinking(&mut self, content: &str) {
        self.thinking.push_str(content);
    }

    /// 终局：`content` 是**权威全文**，覆盖本地累积（漏帧兜底）。
    pub fn finish(&mut self, outcome: AsideOutcome<'_>) {
        self.answer = outcome.content.to_owned();
        if let Some(thinking) = outcome.thinking {
            self.thinking = thinking.to_owned();
        }
        self.note = note(
            outcome.tools_ignored,
            outcome.prompt_tokens,
            outcome.completion_tokens,
            outcome.cached_tokens,
        );
        self.phase = Phase::Done;
    }

    /// 失败：文案取代正文（渲染用 error 色），相转 Failed。
    ///
    /// **终局单调**：`Done` 是终态，迟到的失败（`aside_done` 先到、HTTP 往返随后
    /// 超时 / 409）不得把用户正在读的答案换成错误——丢的不是状态，是内容。
    pub fn fail(&mut self, message: impl Into<String>) {
        if self.phase == Phase::Done {
            return;
        }
        self.answer = message.into();
        self.note.clear();
        self.phase = Phase::Failed;
    }

    /// 正文顶行的钉住位置（`None` = tail-follow）—— [`render`] 读它画窗口、滚轮读它算步长。
    pub fn scroll_top(&self) -> Option<usize> {
        self.scroll_top
    }

    /// 向上滚 `rows` 行（离开 tail-follow，钉住新的顶行）。返回视图是否真的动了。
    ///
    /// 已经在顶端（`0`）或内容装得下时什么都不变、返回 `false`：滚轮事件因此不会
    /// 变成一个「没变化的重绘」。
    pub fn scroll_up(&mut self, rows: usize, total_lines: usize, card_height: u16) -> bool {
        let cur = first_row(total_lines, card_height, self.scroll_top);
        let next = cur.saturating_sub(rows);
        self.scroll_top = anchor(next, total_lines, card_height);
        next != cur
    }

    /// 向下滚 `rows` 行；滚到 `max_start` 即回到 tail-follow。返回视图是否真的动了。
    pub fn scroll_down(&mut self, rows: usize, total_lines: usize, card_height: u16) -> bool {
        let cur = first_row(total_lines, card_height, self.scroll_top);
        let next = cur
            .saturating_add(rows)
            .min(max_start(total_lines, card_height));
        self.scroll_top = anchor(next, total_lines, card_height);
        next != cur
    }

    /// 换内容（`finish` / `fail`）或终端 resize 之后重新夹紧锚点。
    ///
    /// `render` 每帧也夹一次（状态可以滞后，画出来的窗口不会越界）；这里是让**状态**
    /// 跟上：越过底边的锚点归一成 `None`，否则「显示着末尾」与「钉在旧位置」会各说各话
    /// （resize 变大再变小就会复活一个用户早已离开的位置）。
    ///
    /// **已知限制（与 `finish` 换内容并列）**：夹紧只按行数、因此只对**高度**变化成立。
    /// 终端宽度变了之后折行整体重排，同一个行号指向的是另一段文字 —— 锚点夹得住（不会
    /// 越界），但阅读位置会跳到别处，且不会自动归一成 tail-follow。等宽终端里宽度不变
    /// 就没有这个问题；真要做「按内容锚定」得把锚点换成行内容或字符偏移（本卡片不做）。
    pub fn clamp_scroll(&mut self, total_lines: usize, card_height: u16) {
        self.scroll_top = self
            .scroll_top
            .and_then(|top| anchor(top, total_lines, card_height));
    }

    /// 正文行（含 `Q:` 行与注脚），按内容宽渲染。
    ///
    /// 调用方先量它、再排版、最后把它交给 [`render`] —— 量一次、画一次，高度与内容
    /// 出自同一个函数。
    pub fn lines(&self, width: u16, palette: &ThemePalette) -> Vec<Line<'static>> {
        let width = width.max(1);
        let mut lines = self.question_lines(width, palette);
        match self.phase {
            // 失败文案是给用户读的一句话（不是 markdown）——整段 error 色。
            Phase::Failed => {
                lines.push(Line::default());
                for row in wrap_plain_text(&self.answer, width as usize) {
                    lines.push(Line::from(Span::styled(
                        row,
                        Style::default().fg(palette.danger),
                    )));
                }
            }
            // 已终结但正文为空：绝不能画成「还在等」（会等一个不会来的东西）。
            Phase::Done if self.answer.trim().is_empty() => {
                lines.push(Line::from(Span::styled(
                    "(no answer)",
                    Style::default().fg(palette.danger),
                )));
            }
            _ if self.answer.trim().is_empty() => {
                let thinking = self.thinking_tail();
                if thinking.is_empty() {
                    lines.push(Line::from(Span::styled(
                        WAITING,
                        Style::default().fg(palette.dim),
                    )));
                } else {
                    for row in thinking {
                        lines.push(Line::from(Span::styled(
                            row,
                            Style::default().fg(palette.dim),
                        )));
                    }
                }
            }
            _ => {
                lines.push(Line::default());
                for line in render_markdown_lines(&self.answer, Some(width), palette) {
                    append_answer_line(&mut lines, line, usize::from(width));
                }
            }
        }
        if !self.note.is_empty() {
            lines.push(Line::default());
            lines.push(Line::from(Span::styled(
                self.note.clone(),
                Style::default().fg(palette.dim),
            )));
        }
        lines
    }

    /// `Q: <问题>`（强调色）；折行时续行缩进到问题的列（`   `）。
    fn question_lines(&self, width: u16, palette: &ThemePalette) -> Vec<Line<'static>> {
        let style = Style::default().fg(palette.accent);
        let indent = QUESTION_PREFIX.len() as u16;
        // 前缀自己就快占满一行时，问题退化成整行（否则每行只剩一两列）。
        let body_width = width.saturating_sub(indent).max(1);
        let text = self.question.trim();
        wrap_plain_text(text, body_width as usize)
            .into_iter()
            .enumerate()
            .map(|(index, row)| {
                let prefix = if index == 0 {
                    QUESTION_PREFIX
                } else {
                    QUESTION_INDENT
                };
                Line::from(Span::styled(format!("{prefix}{row}"), style))
            })
            .collect()
    }

    /// 等待态预览：thinking 的最近两行非空行（顺序保持原文）。
    fn thinking_tail(&self) -> Vec<String> {
        let mut rows: Vec<String> = self
            .thinking
            .lines()
            .filter(|line| !line.trim().is_empty())
            .map(|line| line.trim_end().to_owned())
            .collect();
        if rows.len() > 2 {
            rows.drain(..rows.len() - 2);
        }
        rows
    }
}

fn append_answer_line(lines: &mut Vec<Line<'static>>, line: MarkdownLine, width: usize) {
    if !line
        .segments
        .iter()
        .any(|seg| seg.kind == SegmentKind::CodeBlock)
    {
        lines.push(Line::from(line));
        return;
    }

    // Segment boundaries can run through a grapheme, so measure the joined text as well.
    let text = Span::raw(line.to_plain());
    let graphemes = || text.styled_graphemes(Style::default());
    if line.width() <= width
        && graphemes()
            .map(|g| usize::from(g.symbol.cell_width()))
            .sum::<usize>()
            <= width
    {
        lines.push(Line::from(line));
        return;
    }

    let mut styles = line.segments.iter().scan(0, |end, segment| {
        *end += segment.text.len();
        Some((*end, segment.style))
    });
    let (mut style_end, mut style) = (0, Style::default());
    let mut row = Vec::new();
    let mut remaining = width;
    let mut previous_end = 0;
    for grapheme in graphemes() {
        let offset = grapheme.symbol.as_ptr().addr() - text.content.as_ptr().addr();
        while offset >= style_end {
            (style_end, style) = styles
                .next()
                .expect("grapheme starts inside a source segment");
        }

        // Keep bytes filtered from painting (e.g. tabs) in their original text order.
        push_code_span(&mut row, &text.content[previous_end..offset], style);
        previous_end = offset + grapheme.symbol.len();

        let columns = usize::from(grapheme.symbol.cell_width());
        let (symbol, columns) = if columns > width {
            ("�", 1)
        } else {
            (grapheme.symbol, columns)
        };
        if columns > remaining {
            lines.push(Line::from(std::mem::take(&mut row)));
            remaining = width;
        }
        push_code_span(&mut row, symbol, style);
        remaining -= columns;
    }
    push_code_span(&mut row, &text.content[previous_end..], style);
    lines.push(Line::from(row));
}

fn push_code_span(row: &mut Vec<Span<'static>>, text: &str, style: Style) {
    if text.is_empty() {
        return;
    }
    if let Some(last) = row.last_mut()
        && last.style == style
    {
        last.content.to_mut().push_str(text);
    } else {
        row.push(Span::styled(text.to_owned(), style));
    }
}

/// 卡片的内容宽：扣掉两条竖边与左右各一格空气。
pub fn content_width(card_width: u16) -> u16 {
    card_width.saturating_sub(2 + PAD * 2)
}

/// 正文可见行数：随内容增长，上限 `max(1, terminal_rows/3 - 1)`、下限 1。
///
/// 上限是"约终端高度三分之一"的落地：24 行终端最多 7 行正文（卡片共 8 行）。
fn body_rows(body_lines: usize, terminal_rows: u16) -> u16 {
    let cap = terminal_rows.saturating_div(3).saturating_sub(1).max(1) as usize;
    body_lines.clamp(1, cap.max(1)) as u16
}

/// 卡片总高（标题行 + 正文行）。
pub fn height(body_lines: usize, terminal_rows: u16) -> u16 {
    1 + body_rows(body_lines, terminal_rows)
}

/// 这张卡片在 `width` 列上画得出来吗（画不出来就不该占版面）。
pub fn fits(width: u16) -> bool {
    width >= MIN_CARD_WIDTH
}

/// 正文的可见行数：卡片总高减掉一行标题。
fn visible_rows(card_height: u16) -> usize {
    card_height.saturating_sub(1) as usize
}

/// 滚动的上限：总行数减掉可见正文行（`0` = 滚不动）。
///
/// `0` 有两种来源：内容装得下，或者卡片被挤到只剩标题行（一行正文都看不见 —— 这时
/// "滚"没有任何可见效果，不该逐格改锚点、逐格重绘）。
fn max_start(total_lines: usize, card_height: u16) -> usize {
    match visible_rows(card_height) {
        0 => 0,
        visible => total_lines.saturating_sub(visible),
    }
}

/// 正文从第几行开始画：`None` = tail-follow（对齐末尾），`Some(top)` 钉住顶行。
///
/// 行数口径（[`visible_rows`] / [`max_start`]）只此一处，[`render`] 的窗口与
/// [`AsideCard`] 的滚动 / 夹紧共用它（`total_lines` 永远是 `AsideCard::lines(…).len()`，
/// `card_height` 永远是卡片真实绘制矩形的高）。`top` 越过底边时夹到 `max_start` ——
/// 状态可以滞后一帧，画出来的窗口不会越界。
fn first_row(total_lines: usize, card_height: u16, scroll_top: Option<usize>) -> usize {
    let max = max_start(total_lines, card_height);
    scroll_top.unwrap_or(max).min(max)
}

/// 候选顶行归一化后的锚点：越过底边即 `None`（tail-follow）。
///
/// 「滚到 `max_start` 时回到 `None`」因此是每个入口都成立的一条规则，而不是滚轮
/// 那一支的特例。
fn anchor(top: usize, total_lines: usize, card_height: u16) -> Option<usize> {
    (top < max_start(total_lines, card_height)).then_some(top)
}

/// 画卡片：标题行、左右两条竖边、正文窗口（tail-follow 或钉在 `scroll_top`）。
///
/// 正文窗口走 `first_row`（与滚动 / 夹紧共用同一套行数口径），只画窗口里那几行：
/// 钉住时 `lines[start..]` 比可见行多，不截会写到 `area.bottom()` 之外。
/// 标题的 `wheel` 提示只在真的滚得动时出现（`max_start` > 0）。
pub fn render(
    buf: &mut Buffer,
    area: Rect,
    lines: &[Line<'static>],
    scroll_top: Option<usize>,
    palette: &ThemePalette,
) {
    if !fits(area.width) || area.height == 0 {
        return;
    }
    let ink = Style::default().fg(palette.tool_result);
    let visible = visible_rows(area.height);
    let start = first_row(lines.len(), area.height, scroll_top);

    // 标题行（上边框）：`╭─ BTW ─ Esc close ─…─╮`（正文滚得动时多一段 `wheel`）。
    buf.set_line(
        area.x,
        area.y,
        &title_row(area.width, max_start(lines.len(), area.height) > 0, palette),
        area.width,
    );

    // 左右两条竖边（没有下边框：卡片与输入卡连成一个整体）。
    let bottom = area.bottom();
    for y in (area.y + 1)..bottom {
        buf.set_span(area.x, y, &Span::styled("│", ink), 1);
        buf.set_span(area.right() - 1, y, &Span::styled("│", ink), 1);
    }

    // 正文：从 `start` 起的可见行（tail-follow 时就是末尾那几行）。
    let width = content_width(area.width);
    for (index, line) in lines[start..].iter().take(visible).enumerate() {
        buf.set_line(area.x + 1 + PAD, area.y + 1 + index as u16, line, width);
    }
}

/// 标题行：`BTW` 强调色、提示 dim、边框与填充用卡片墨。
///
/// 提示恒为 `Esc close`（有卡片就先关卡，见 `app::modal` 的阶梯）；`scrollable`
/// （正文滚得动）时多带一段 `wheel` —— 点名真实手势：卡片只认滚轮 / 触摸板，键盘
/// 不滚卡片（见模块注记）。
fn title_row(width: u16, scrollable: bool, palette: &ThemePalette) -> Line<'static> {
    let ink = Style::default().fg(palette.tool_result);
    let hint = Style::default().fg(palette.dim);
    let brand = Style::default().fg(palette.accent);
    let mut spans = vec![
        Span::styled("╭", ink),
        Span::styled("─", ink),
        Span::styled(" BTW ", brand),
    ];
    // `─` + 提示 + `╭─` + ` BTW ` + 右角：窄卡片放不下时整块丢掉，只留 ` BTW `。
    let hint_text = if scrollable {
        " Esc close · wheel "
    } else {
        " Esc close "
    };
    const FIXED: usize = 2 + 5 + 1; // `╭─` + ` BTW ` + 右角
    // 提示的宽度按**显示列**算（`·` 两字节一列），与下面 `Span::width` 的填充
    // 算术同一个口径。
    if (width as usize) >= FIXED + 1 + unicode_width::UnicodeWidthStr::width(hint_text) {
        spans.push(Span::styled("─", ink));
        spans.push(Span::styled(hint_text, hint));
    }
    let used: usize = spans.iter().map(Span::width).sum::<usize>() + 1; // + 右角
    let fill = (width as usize).saturating_sub(used);
    spans.push(Span::styled("─".repeat(fill), ink));
    spans.push(Span::styled("╮", ink));
    Line::from(spans)
}

/// 注脚：`ignored 2 tool calls · 1.20k tokens · 83.33% cached`（空项不出现）。
fn note(
    tools_ignored: &[String],
    prompt_tokens: i64,
    completion_tokens: i64,
    cached_tokens: i64,
) -> String {
    let mut parts: Vec<String> = Vec::new();
    if !tools_ignored.is_empty() {
        let n = tools_ignored.len();
        let plural = if n == 1 { "" } else { "s" };
        parts.push(format!("ignored {n} tool call{plural}"));
    }
    let total = prompt_tokens.saturating_add(completion_tokens);
    if total > 0 {
        parts.push(format!("{} tokens", format::tokens(total)));
    }
    if let Some(rate) = format::hit_rate(cached_tokens, prompt_tokens) {
        parts.push(format!("{} cached", format::percent(rate)));
    }
    parts.join(" · ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Appearance;
    use ratatui::buffer::Buffer;

    fn palette() -> ThemePalette {
        ThemePalette {
            appearance: Appearance::Dark,
            ..ThemePalette::default()
        }
    }

    fn text_of(line: &Line<'_>) -> String {
        line.spans
            .iter()
            .map(|span| span.content.as_ref())
            .collect()
    }

    fn done_card() -> AsideCard {
        let mut card = AsideCard::new("req-1", "why is the build broken?");
        card.finish(AsideOutcome {
            content: "the lockfile drifted",
            thinking: None,
            tools_ignored: &["Bash".to_owned()],
            prompt_tokens: 1200,
            completion_tokens: 80,
            cached_tokens: 1000,
        });
        card
    }

    #[test]
    fn the_title_row_states_the_brand_and_the_escape() {
        let row = text_of(&title_row(60, false, &palette()));
        assert!(row.starts_with("╭─ BTW ─ Esc close "), "{row}");
        assert!(row.ends_with('╮'), "{row}");
        assert_eq!(unicode_width_of(&row), 60, "the border fills its width");
    }

    /// 内容滚得动时提示多一段 `wheel`（点名真实手势：卡片只认滚轮 / 触摸板）；
    /// 不溢出时不写。
    ///
    /// 提示恒为 `Esc close`：有卡片时 Esc 先关卡片，与主 turn 是否在飞无关
    /// （阶梯在 `app::modal`），`Esc interrupt` 这一档不存在。
    #[test]
    fn the_hint_names_the_wheel_only_when_the_body_overflows() {
        let overflowing = text_of(&title_row(60, true, &palette()));
        assert!(overflowing.contains(" Esc close · wheel "), "{overflowing}");
        assert_eq!(unicode_width_of(&overflowing), 60);

        let fitting = text_of(&title_row(60, false, &palette()));
        assert!(fitting.contains(" Esc close "), "{fitting}");
        assert!(!fitting.contains("wheel"), "{fitting}");
        assert!(!fitting.contains("interrupt"), "{fitting}");
    }

    #[test]
    fn a_narrow_card_drops_the_hint_whole() {
        // 12 列：`╭─ BTW ─╮` 放得下，提示放不下 —— 提示整块消失，不留半截
        // （带 `wheel` 的那一份更长，同样整块丢）。
        for scrollable in [false, true] {
            let row = text_of(&title_row(12, scrollable, &palette()));
            assert!(row.starts_with("╭─ BTW "), "{row}");
            assert!(!row.contains("Esc"), "{row}");
            assert!(!row.contains("wheel"), "{row}");
            assert_eq!(unicode_width_of(&row), 12);
        }
    }

    /// 画不出来的宽度不许出现在版面上（`app` 的 `aside_h` 读同一个谓词）。
    #[test]
    fn a_card_narrower_than_the_minimum_is_not_drawable() {
        assert!(fits(MIN_CARD_WIDTH));
        assert!(!fits(MIN_CARD_WIDTH - 1));
        let card = done_card();
        let mut buf = Buffer::empty(Rect::new(0, 0, MIN_CARD_WIDTH - 1, 4));
        let area = Rect::new(0, 0, MIN_CARD_WIDTH - 1, 4);
        render(
            &mut buf,
            area,
            &card.lines(content_width(area.width), &palette()),
            None,
            &palette(),
        );
        // 一个格子都没写（早退）。
        assert!(
            (0..area.height).all(|y| (0..area.width).all(|x| buf[(x, y)].symbol() == " ")),
            "an undrawable card must not paint"
        );
    }

    /// Done 但正文为空：不许装作还在等（那会等一个不会来的东西）。
    #[test]
    fn a_done_card_without_text_does_not_pose_as_waiting() {
        let mut card = AsideCard::new("req-1", "why?");
        card.finish(AsideOutcome {
            content: "",
            thinking: None,
            tools_ignored: &[],
            prompt_tokens: 0,
            completion_tokens: 0,
            cached_tokens: 0,
        });
        let lines: Vec<String> = card
            .lines(content_width(40), &palette())
            .iter()
            .map(text_of)
            .collect();
        assert!(
            lines.iter().any(|row| row.contains("(no answer)")),
            "{lines:?}"
        );
        assert!(!lines.iter().any(|row| row == WAITING), "{lines:?}");
    }

    #[test]
    fn a_done_card_shows_the_question_the_answer_and_the_footnote() {
        let card = done_card();
        let lines = card.lines(content_width(60), &palette());
        let rendered: Vec<String> = lines.iter().map(text_of).collect();
        assert_eq!(rendered[0], "Q: why is the build broken?");
        assert!(
            rendered
                .iter()
                .any(|row| row.contains("the lockfile drifted")),
            "{rendered:?}"
        );
        let note = rendered.last().unwrap();
        assert!(note.contains("ignored 1 tool call"), "{note}");
        assert!(note.contains("1.28k tokens"), "{note}");
        assert!(note.contains("83.33% cached"), "{note}");
    }

    #[test]
    fn a_running_card_waits_and_prefers_the_thinking_tail() {
        let mut card = AsideCard::new("req-1", "why?");
        let lines: Vec<String> = card
            .lines(content_width(40), &palette())
            .iter()
            .map(text_of)
            .collect();
        assert_eq!(lines.last().unwrap(), WAITING);

        card.thinking = "first\nsecond\nthird".into();
        let lines: Vec<String> = card
            .lines(content_width(40), &palette())
            .iter()
            .map(text_of)
            .collect();
        assert_eq!(lines, vec!["Q: why?", "second", "third"], "最近两行");
        assert!(
            !lines.iter().any(|row| row == WAITING),
            "thinking 取代等待文案"
        );
    }

    /// 流式 reasoning 到达时等待态显示最近两行（答案在它后面到）。
    #[test]
    fn streamed_thinking_fills_the_waiting_state() {
        let mut card = AsideCard::new("req-1", "why?");
        card.push_thinking("first thought");
        card.push_thinking("\nsecond thought");
        let lines: Vec<String> = card
            .lines(content_width(40), &palette())
            .iter()
            .map(text_of)
            .collect();
        assert_eq!(
            lines,
            vec!["Q: why?", "first thought", "second thought"],
            "等待态：最近两行非空 thinking"
        );
        assert!(!lines.iter().any(|row| row == WAITING));

        // 正文到达后思考让位（设计稿：无正文时才显示 thinking）。
        card.push_delta("the answer");
        let lines: Vec<String> = card
            .lines(content_width(40), &palette())
            .iter()
            .map(text_of)
            .collect();
        assert!(
            lines.iter().any(|row| row.contains("the answer")),
            "{lines:?}"
        );
        assert!(
            !lines.iter().any(|row| row.contains("first thought")),
            "正文在场时不渲染思考：{lines:?}"
        );
    }

    #[test]
    fn a_failed_card_shows_its_message_in_the_error_ink() {
        let mut card = AsideCard::new("req-1", "why?");
        card.fail("Aside failed: model returned no text");
        let palette = palette();
        let lines = card.lines(content_width(40), &palette);
        let failure = lines
            .iter()
            .find(|line| text_of(line).contains("model returned no text"))
            .expect("failure message is the body");
        assert_eq!(failure.spans[0].style.fg, Some(palette.danger));
        assert!(card.note.is_empty(), "失败没有注脚（没有用量可说）");
    }

    /// 终局单调：`Done` 之后的失败（迟到的 HTTP 超时 / 409）不得抹掉答案。
    ///
    /// 丢的不是状态，是用户正在读的内容：`aside_done` 先到、回执随后失败时，答案必须
    /// 留在屏幕上。
    #[test]
    fn a_late_failure_does_not_erase_a_done_answer() {
        let mut card = done_card();
        let note = card.note.clone();
        assert_eq!(card.phase, Phase::Done);

        card.fail("Aside failed: HTTP request failed: timed out");

        assert_eq!(card.phase, Phase::Done, "Done 是终态");
        assert_eq!(card.answer, "the lockfile drifted");
        assert_eq!(card.note, note, "注脚也保留");
    }

    #[test]
    fn done_overwrites_the_streamed_answer() {
        let mut card = AsideCard::new("req-1", "why?");
        card.push_delta("partial");
        card.push_delta(" answer");
        assert_eq!(card.answer, "partial answer");
        card.finish(AsideOutcome {
            content: "the whole answer",
            thinking: Some("thought"),
            tools_ignored: &[],
            prompt_tokens: 0,
            completion_tokens: 0,
            cached_tokens: 0,
        });
        assert_eq!(card.answer, "the whole answer", "done 是权威全文");
        assert_eq!(card.thinking, "thought");
        assert!(card.note.is_empty(), "没有用量就没有注脚");
    }

    #[test]
    fn the_body_height_grows_then_caps_at_a_third_of_the_terminal() {
        assert_eq!(body_rows(0, 24), 1, "空内容也留一行（不许 0 高度）");
        assert_eq!(body_rows(3, 24), 3);
        assert_eq!(body_rows(50, 24), 7, "24 行的上限是 7 行正文");
        assert_eq!(height(50, 24), 8, "标题行 + 正文");
        // 极矮终端：上限至少 1（否则卡片算出 0 行正文）。
        assert_eq!(body_rows(50, 2), 1);
        assert_eq!(height(50, 1), 2);
    }

    #[test]
    fn render_draws_three_edges_and_the_tail_of_the_body() {
        let card = done_card();
        let area = Rect::new(0, 0, 40, 4);
        let width = content_width(area.width);
        let lines = card.lines(width, &palette());
        let mut buf = Buffer::empty(area);
        render(&mut buf, area, &lines, None, &palette());

        // 上边框 + 左右竖边；最后一行没有下边框（与输入卡相连）。
        let row = |y: u16| -> String {
            (0..area.width)
                .map(|x| buf[(x, y)].symbol().to_owned())
                .collect()
        };
        assert!(row(0).starts_with("╭─ BTW "), "{}", row(0));
        assert!(row(1).starts_with('│'), "{}", row(1));
        assert!(row(3).ends_with('│'), "{}", row(3));
        assert!(!row(3).contains('╰'), "no bottom edge: {}", row(3));
        // 尾部可见：4 行里 3 行正文 = 答案 + 注脚（Q 行被顶出去）。
        let body: Vec<String> = (1..4).map(row).collect();
        assert!(
            body.iter().any(|line| line.contains("tokens")),
            "the footnote survives: {body:?}"
        );
    }

    // ── 滚动 ────────────────────────────────────────────────

    /// 一张长答案的卡片（正文行数远超任何可见窗口）。
    fn long_card() -> AsideCard {
        let mut card = AsideCard::new("req-1", "why?");
        card.finish(AsideOutcome {
            content: &(0..20)
                .map(|n| format!("answer line {n}"))
                .collect::<Vec<_>>()
                .join("\n\n"),
            thinking: None,
            tools_ignored: &[],
            prompt_tokens: 0,
            completion_tokens: 0,
            cached_tokens: 0,
        });
        card
    }

    /// 新卡片从 tail-follow 开始；可见窗口的切片是末尾那几行。
    #[test]
    fn a_new_card_follows_the_tail_of_the_body() {
        let card = AsideCard::new("req-1", "why?");
        assert_eq!(card.scroll_top(), None, "新卡片 = tail-follow");
        // 10 行内容、4 行高的卡片（3 行正文）：tail-follow 从第 7 行起。
        assert_eq!(first_row(10, 4, None), 7);
        assert_eq!(first_row(2, 4, None), 0, "装得下 = 从第 0 行起");
        assert_eq!(first_row(10, 4, Some(3)), 3, "钉住 = 就是它");
        assert_eq!(first_row(10, 4, Some(9)), 7, "越界的锚点夹到底边");
    }

    /// 上滚钉住新的顶行、到顶夹紧；下滚回到底边恢复 tail-follow。
    ///
    /// 10 行内容 + 4 行高卡片（3 行正文）→ `max_start = 7`，步长 3 行。
    #[test]
    fn scrolling_pins_the_top_row_and_clamps_at_both_edges() {
        let mut card = long_card();
        let total = card.lines(content_width(40), &palette()).len();
        assert!(total > 10, "fixture must overflow: {total}");
        let (total_lines, height) = (total, 4u16);
        let visible = visible_rows(height);
        let bottom = max_start(total_lines, height);
        assert_eq!(bottom, total_lines - visible);

        // 上滚：钉住底边以上的位置。
        assert!(card.scroll_up(3, total_lines, height));
        assert_eq!(card.scroll_top(), Some(bottom - 3));
        assert_eq!(
            first_row(total_lines, height, card.scroll_top()),
            bottom - 3
        );

        // 一直上滚到顶：到 0 之后不再动（返回 false，状态留在 0）。
        while card.scroll_top() != Some(0) {
            assert!(card.scroll_up(3, total_lines, height));
        }
        assert!(!card.scroll_up(3, total_lines, height), "已经在顶端");
        assert_eq!(card.scroll_top(), Some(0));

        // 下滚：一格格往底边走，踩到底边那一步就回到 tail-follow。
        let mut steps = 0;
        while card.scroll_top().is_some() {
            assert!(card.scroll_down(3, total_lines, height));
            steps += 1;
            assert!(steps < 100, "must reach the bottom edge");
        }
        assert_eq!(
            first_row(total_lines, height, card.scroll_top()),
            bottom,
            "回到末尾 = tail-follow"
        );
        assert!(!card.scroll_down(3, total_lines, height), "已经在底端");
        assert_eq!(card.scroll_top(), None, "底端不重新钉住");
    }

    /// 内容装得下时不滚（滚轮吃掉事件、不重绘的判据）。
    #[test]
    fn a_card_that_fits_does_not_scroll() {
        let mut card = AsideCard::new("req-1", "why?");
        assert!(!card.scroll_up(3, 2, 4), "两行内容装得下 3 行正文");
        assert_eq!(card.scroll_top(), None);
        assert!(!card.scroll_down(3, 2, 4));
        assert_eq!(card.scroll_top(), None);
    }

    /// 卡片被挤到只剩标题行（可见正文 0 行）：一行正文都看不见，滚轮无事可做 ——
    /// 不逐格挪锚点、不逐格重绘（`Ignored` 的判据同「内容装得下」）。
    #[test]
    fn a_title_only_card_cannot_scroll() {
        let mut card = long_card();
        let total = card.lines(content_width(40), &palette()).len();
        assert!(!card.scroll_up(3, total, 1));
        assert!(!card.scroll_down(3, total, 1));
        assert_eq!(card.scroll_top(), None);
        assert_eq!(first_row(total, 1, None), 0);
        assert_eq!(
            first_row(total, 1, Some(3)),
            0,
            "没有可见行：顶行只能停在 0，画不出任何正文"
        );
    }

    /// 流式追加内容时，钉住的**顶行**不漂移（钉的是行号，不是"距底行数"）。
    #[test]
    fn streaming_keeps_the_pinned_top_row_in_place() {
        let mut card = AsideCard::new("req-1", "why?");
        card.push_delta("line 0\n");
        for n in 1..30 {
            card.push_delta(&format!("line {n}\n"));
        }
        let total = card.lines(content_width(40), &palette()).len();
        let height = 4u16;
        assert!(card.scroll_up(3, total, height));
        let pinned = card.scroll_top().expect("pinned");
        assert!(pinned > 0);

        // 流式再追加几段：总行数变多，顶行还是那个行号。
        for n in 30..45 {
            card.push_delta(&format!("line {n}\n"));
        }
        let grown = card.lines(content_width(40), &palette()).len();
        assert!(grown > total, "the body grew: {total} → {grown}");
        assert_eq!(card.scroll_top(), Some(pinned), "锚点没动");
        assert_eq!(
            first_row(grown, height, card.scroll_top()),
            pinned,
            "画出来的顶行仍是原来那一行（不随流式漂移）"
        );
    }

    /// `finish` 换成更短的权威全文：锚点重新夹紧（`clamp_scroll` 归一成 tail-follow，
    /// `render` 也不越界画）。
    #[test]
    fn finishing_with_shorter_content_clamps_the_pin() {
        let mut card = AsideCard::new("req-1", "why?");
        for n in 0..20 {
            card.push_delta(&format!("partial line {n}\n\n"));
        }
        let total = card.lines(content_width(40), &palette()).len();
        let height = 4u16;
        assert!(
            total > visible_rows(height),
            "fixture must overflow: {total}"
        );
        assert!(card.scroll_up(3, total, height));
        assert!(card.scroll_top().is_some(), "pinned above the bottom edge");

        card.finish(AsideOutcome {
            content: "short",
            thinking: None,
            tools_ignored: &[],
            prompt_tokens: 0,
            completion_tokens: 0,
            cached_tokens: 0,
        });
        let after = card.lines(content_width(40), &palette()).len();
        assert!(after <= visible_rows(height), "the new body fits: {after}");
        // 换内容之后 draw 会调这一条：越过底边的锚点回到 tail-follow。
        card.clamp_scroll(after, height);
        assert_eq!(card.scroll_top(), None, "短答案 = tail-follow");
        assert_eq!(first_row(after, height, card.scroll_top()), 0);
    }

    /// `clamp_scroll` 在 resize 上也是同一条规则：锚点越过新底边就归一成 tail-follow，
    /// 否则变大再变小会复活一个用户早已离开的位置。
    #[test]
    fn clamping_follows_the_window_height() {
        let mut card = long_card();
        let total = card.lines(content_width(40), &palette()).len();
        // 4 行高（3 行正文）、钉在顶端。
        assert!(card.scroll_up(total, total, 4));
        assert_eq!(card.scroll_top(), Some(0));

        // 终端变高：卡片能装下全部内容 —— 锚点归一成 tail-follow。
        let tall = (total + 1) as u16;
        card.clamp_scroll(total, tall);
        assert_eq!(card.scroll_top(), None, "装得下了 → tail-follow");

        // 再变矮回来：tail-follow 不会复活那个旧锚点。
        card.clamp_scroll(total, 4);
        assert_eq!(card.scroll_top(), None);
        assert_eq!(first_row(total, 4, card.scroll_top()), total - 3);
    }

    /// 滚动后画的是窗口里那一段（不是永远画尾部），且不越出卡片矩形。
    #[test]
    fn render_draws_the_pinned_slice_inside_the_card() {
        let card = long_card();
        let palette = palette();
        let area = Rect::new(0, 0, 40, 4);
        let lines = card.lines(content_width(area.width), &palette);
        let body: Vec<String> = lines.iter().map(text_of).collect();

        // 钉在第 2 行：卡片正文三行画的就是 lines[2..5]。
        let mut buf = Buffer::empty(area);
        render(&mut buf, area, &lines, Some(2), &palette);
        let drawn: Vec<String> = (1..4)
            .map(|y| {
                (0..area.width)
                    .map(|x| buf[(x, y)].symbol().to_owned())
                    .collect()
            })
            .collect();
        for (index, row) in drawn.iter().enumerate() {
            let painted = row.trim_matches(|c| c == '│' || c == ' ');
            assert_eq!(
                painted,
                body[2 + index].trim(),
                "row {index} should hold body[{}]",
                2 + index
            );
        }
        // 标题带 `scroll`（内容溢出）。
        let title: String = (0..area.width)
            .map(|x| buf[(x, 0)].symbol().to_owned())
            .collect();
        assert!(title.contains("Esc close · wheel"), "{title}");

        // 越界的锚点夹到底边：画的是尾部（与 tail-follow 一致）。
        let mut buf = Buffer::empty(area);
        render(&mut buf, area, &lines, Some(lines.len() + 99), &palette);
        let last: String = (0..area.width)
            .map(|x| buf[(x, 3)].symbol().to_owned())
            .collect();
        assert!(
            last.contains(body[body.len() - 1].trim()),
            "the last visible row holds the last body line: {last:?} / {:?}",
            body[body.len() - 1]
        );
    }

    /// 卡片只有标题行（正文 0 行可见）时不许写到矩形之外：`lines[start..]` 比可见行
    /// 多，不截就会压到下面那块上。
    #[test]
    fn render_never_paints_past_the_card() {
        let card = long_card();
        let palette = palette();
        let area = Rect::new(0, 0, 40, 1);
        let lines = card.lines(content_width(area.width), &palette);
        let mut buf = Buffer::empty(area);
        // 会在越界时 panic（缓冲区只有这一行）。
        render(&mut buf, area, &lines, Some(3), &palette);
        let title: String = (0..area.width)
            .map(|x| buf[(x, 0)].symbol().to_owned())
            .collect();
        assert!(title.starts_with("╭─ BTW "), "{title}");
        assert!(
            !title.contains("wheel"),
            "一行正文都看不见就不说滚得动: {title}"
        );
    }

    /// `wheel` 提示的边界：`lines.len() == visible`（装得下）不写，恰好隐藏 1 行
    /// （`lines.len() == area.height`，可达：24 行终端下正文 8 行 / 卡片高 8）就写。
    #[test]
    fn the_wheel_hint_starts_at_the_exact_overflow_boundary() {
        let palette = palette();
        let area = Rect::new(0, 0, 40, 4); // 1 行标题 + 3 行正文
        let title = |count: usize| -> String {
            let lines: Vec<Line<'static>> =
                (0..count).map(|n| Line::from(format!("row {n}"))).collect();
            let mut buf = Buffer::empty(area);
            render(&mut buf, area, &lines, None, &palette);
            (0..area.width)
                .map(|x| buf[(x, 0)].symbol().to_owned())
                .collect()
        };
        let fits = title(3);
        assert!(fits.contains("Esc close"), "{fits}");
        assert!(!fits.contains("wheel"), "3 行正文装得下 3 行窗口: {fits}");
        let overflows = title(4);
        assert!(
            overflows.contains("Esc close · wheel"),
            "多出 1 行就该提示滚得动: {overflows}"
        );
    }

    fn unicode_width_of(text: &str) -> usize {
        unicode_width::UnicodeWidthStr::width(text)
    }
}

#[cfg(test)]
mod code_wrap_tests {
    use super::*;
    use ratatui::style::Color;

    #[test]
    fn a_grapheme_crossing_styles_keeps_its_first_style() {
        let blue = Style::new().fg(Color::Blue);
        let red = Style::new().fg(Color::Red);
        let green = Style::new().fg(Color::Green);
        let mut line = MarkdownLine::default();
        line.push_segment(SegmentKind::Border, blue, "│ ");
        line.push_segment(SegmentKind::CodeBlock, red, "12345⚠");
        line.push_segment(SegmentKind::CodeBlock, green, "\u{fe0f} e");
        line.push_segment(SegmentKind::CodeBlock, red, "\u{301} 👩");
        line.push_segment(SegmentKind::CodeBlock, green, "\u{200d}💻中  Z");

        let mut rows = Vec::new();
        append_answer_line(&mut rows, line, 8);
        assert_eq!(
            rows,
            [
                Line::from(vec![Span::styled("│ ", blue), Span::styled("12345", red)]),
                Line::from(vec![
                    Span::styled("⚠️", red),
                    Span::styled(" e\u{301}", green),
                    Span::styled(" 👩‍💻", red)
                ]),
                Line::from(Span::styled("中  Z", green)),
            ]
        );

        let mut frame = Buffer::empty(Rect::new(0, 0, 8, 3));
        for (y, row) in rows.iter().enumerate() {
            frame.set_line(0, y as u16, row, 8);
        }
        assert_eq!(frame[(0, 1)].symbol(), "⚠️");
        assert_eq!(frame[(3, 1)].symbol(), "e\u{301}");
        assert_eq!(frame[(5, 1)].symbol(), "👩‍💻");
        assert_eq!(frame[(0, 2)].symbol(), "中");
    }

    #[test]
    fn measuring_styles_separately_can_miss_an_overflow() {
        let red = Style::new().fg(Color::Red);
        let green = Style::new().fg(Color::Green);
        let mut line = MarkdownLine::default();
        line.push_segment(SegmentKind::CodeBlock, red, "abc⚠");
        line.push_segment(SegmentKind::CodeBlock, green, "\u{fe0f}");
        assert_eq!(line.width(), 4);

        let mut rows = Vec::new();
        append_answer_line(&mut rows, line, 4);
        assert_eq!(
            rows,
            [
                Line::from(Span::styled("abc", red)),
                Line::from(Span::styled("⚠️", red))
            ]
        );
    }

    #[test]
    fn a_grapheme_wider_than_the_line_leaves_the_following_text_drawable() {
        let mut line = MarkdownLine::default();
        line.push_segment(SegmentKind::CodeBlock, Style::default(), "中文A");
        let mut rows = Vec::new();
        append_answer_line(&mut rows, line, 1);
        assert_eq!(rows, [Line::raw("�"), Line::raw("�"), Line::raw("A")]);
    }

    #[test]
    fn folding_keeps_invisible_control_bytes_in_order() {
        let mut line = MarkdownLine::default();
        let source = "\tab c\td\t";
        line.push_segment(SegmentKind::CodeBlock, Style::default(), source);
        let mut rows = Vec::new();
        append_answer_line(&mut rows, line, 3);
        assert_eq!(rows, [Line::raw("\tab "), Line::raw("c\td\t")]);
    }
}
