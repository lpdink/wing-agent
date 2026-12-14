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
//! 超出后只画**尾部**（tail-follow，不做内部滚动条）。
//!
//! 状态与渲染同住一个类型（同 `ui::cells` 的惯例）：[`AsideCard`] 是卡片的样子与当前相，
//! 状态机（认领事件 / 转相 / 清空）在 `app::aside`。

use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::Style;
use ratatui::text::Line;
use ratatui::text::Span;

use crate::config::ThemePalette;
use crate::render::markdown::render_markdown_with_width;
use crate::render::markdown::wrap::wrap_plain_text;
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

/// 一张侧答案卡片：问题 / 答案 / 相 / 注脚 / 思考预览。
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
    /// 一次 `/btw` 的新卡片：问题已定，答案在等。
    pub fn new(request_id: impl Into<String>, question: impl Into<String>) -> Self {
        Self {
            request_id: request_id.into(),
            question: question.into(),
            answer: String::new(),
            phase: Phase::Running,
            note: String::new(),
            thinking: String::new(),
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
                lines.extend(render_markdown_with_width(
                    &self.answer,
                    Some(width),
                    palette,
                ));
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

/// 画卡片：标题行、左右两条竖边、尾部对齐的正文（tail-follow）。
///
/// `esc_closes` 决定标题里的提示：主 turn 空闲时 `Esc` 关卡片，在飞时它先打断
/// turn（卡片留着）—— 提示必须跟着这个事实走，否则旗舰场景（飞行中提问）的标题
/// 是一条假承诺。
pub fn render(
    buf: &mut Buffer,
    area: Rect,
    lines: &[Line<'static>],
    esc_closes: bool,
    palette: &ThemePalette,
) {
    if !fits(area.width) || area.height == 0 {
        return;
    }
    let ink = Style::default().fg(palette.tool_result);

    // 标题行（上边框）：`╭─ BTW ─ Esc close ─…─╮`。
    buf.set_line(
        area.x,
        area.y,
        &title_row(area.width, esc_closes, palette),
        area.width,
    );

    // 左右两条竖边（没有下边框：卡片与输入卡连成一个整体）。
    let bottom = area.bottom();
    for y in (area.y + 1)..bottom {
        buf.set_span(area.x, y, &Span::styled("│", ink), 1);
        buf.set_span(area.right() - 1, y, &Span::styled("│", ink), 1);
    }

    // 正文尾部对齐：内容超出可见行数时保留下半段（最新的一段与注脚）。
    let visible = area.height.saturating_sub(1) as usize;
    let start = lines.len().saturating_sub(visible);
    let width = content_width(area.width);
    for (index, line) in lines[start..].iter().enumerate() {
        buf.set_line(area.x + 1 + PAD, area.y + 1 + index as u16, line, width);
    }
}

/// 标题行：`BTW` 强调色、提示 dim、边框与填充用卡片墨。
fn title_row(width: u16, esc_closes: bool, palette: &ThemePalette) -> Line<'static> {
    let ink = Style::default().fg(palette.tool_result);
    let hint = Style::default().fg(palette.dim);
    let brand = Style::default().fg(palette.accent);
    let mut spans = vec![
        Span::styled("╭", ink),
        Span::styled("─", ink),
        Span::styled(" BTW ", brand),
    ];
    // `─` + 提示 + `╭─` + ` BTW ` + 右角：窄卡片放不下时整块丢掉，只留 ` BTW `。
    let hint_text = if esc_closes {
        " Esc close "
    } else {
        // turn 在飞：Esc 先打断它，卡片留着（Esc 阶梯在 `app::modal`）。
        " Esc interrupt "
    };
    const FIXED: usize = 2 + 5 + 1; // `╭─` + ` BTW ` + 右角
    if (width as usize) >= FIXED + 1 + hint_text.len() {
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
        let row = text_of(&title_row(60, true, &palette()));
        assert!(row.starts_with("╭─ BTW ─ Esc close "), "{row}");
        assert!(row.ends_with('╮'), "{row}");
        assert_eq!(unicode_width_of(&row), 60, "the border fills its width");
    }

    /// 主 turn 在飞时 Esc 先打断它（卡片留着）——标题不许写一条假承诺。
    #[test]
    fn the_hint_follows_what_escape_will_really_do() {
        let row = text_of(&title_row(60, false, &palette()));
        assert!(row.contains(" Esc interrupt "), "{row}");
        assert!(!row.contains("Esc close"), "{row}");
        assert_eq!(unicode_width_of(&row), 60);
    }

    #[test]
    fn a_narrow_card_drops_the_hint_whole() {
        // 12 列：`╭─ BTW ─╮` 放得下，提示放不下 —— 提示整块消失，不留半截。
        let row = text_of(&title_row(12, true, &palette()));
        assert!(row.starts_with("╭─ BTW "), "{row}");
        assert!(!row.contains("Esc"), "{row}");
        assert_eq!(unicode_width_of(&row), 12);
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
            true,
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
        render(&mut buf, area, &lines, true, &palette());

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

    fn unicode_width_of(text: &str) -> usize {
        unicode_width::UnicodeWidthStr::width(text)
    }
}
