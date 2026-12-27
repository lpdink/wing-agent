//! AskMessage — renders agent questions to the user.
//!
//! One model ([`AskPanel`]), one renderer ([`AskMessage::to_lines`]): the ask
//! panel (tab bar + confirm page, one question at a time, single/multi-select,
//! a free-form row with an inline editor, and a footer with the key hints).
//!
//! No synthetic identifiers are ever added to options: labels render verbatim
//! and a chosen option is sent back verbatim.

use crate::config::ThemePalette;
use crate::protocol::AskEndState;
use crate::protocol::AskQuestion;
use crate::render::markdown::render_markdown_with_width;
use crate::shared::panels::PANEL_WINDOW;
use crate::shared::panels::ask::AskPanel;
use crate::shared::panels::ask::PanelFinish;
use crate::shared::panels::ask::QuestionState;
use crate::shared::panels::ask::UNANSWERED_PLACEHOLDER;
use crate::shared::panels::window_range;
use crate::ui::panel::Tab;
use crate::ui::panel::TabState;
use crate::ui::panel::cursor_span;
use crate::ui::panel::footer;
use crate::ui::panel::label_span;
use crate::ui::panel::label_style;
use crate::ui::panel::tab_bar;
use ratatui::style::Modifier;
use ratatui::style::Style;
use ratatui::text::Line;
use ratatui::text::Span;
use unicode_width::UnicodeWidthChar;
use unicode_width::UnicodeWidthStr;

/// Description indent under option rows: cursor(2) + number(3) + marker(4)
/// columns — the label always starts at column 9.
const OPTION_DESC_INDENT: usize = 9;
/// Description indent under marker-less rows (free-form / confirm rows):
/// cursor(2) + number(3) columns.
const ROW_DESC_INDENT: usize = 5;

/// An agent question cell — always holds a normalized [`AskPanel`].
#[derive(Debug, Clone)]
pub struct AskMessage {
    /// The normalized panel (render snapshot; interactive state is owned by
    /// the App and mirrored back through `ChatView::update_ask_panel`).
    pub panel: AskPanel,
    /// Esc 此刻会不会打断 turn：`false` = 一张 `/btw` 卡片占着它（先关卡片）。
    ///
    /// 页脚图例跟着它走 —— 卡片在场时不能还写着 `Esc interrupt`。由
    /// `ChatView::set_ask_esc_closes_aside` 统一写入（它同时作废缓存行）。
    pub(crate) esc_closes_aside: bool,
}

impl AskMessage {
    /// Wrap a normalized ask panel into a chat cell.
    pub fn new(panel: AskPanel) -> Self {
        Self {
            panel,
            esc_closes_aside: false,
        }
    }

    /// Render to lines.
    pub fn to_lines(&self, palette: &ThemePalette, width: u16) -> Vec<Line<'static>> {
        panel_lines(&self.panel, palette, width, self.esc_closes_aside)
    }
}

// ── Panel rendering ─────────────────────────────────────────────

/// Render the panel: tab bar, current page (live) or the Q&A record (settled).
fn panel_lines(
    panel: &AskPanel,
    palette: &ThemePalette,
    width: u16,
    esc_closes_aside: bool,
) -> Vec<Line<'static>> {
    let mut lines: Vec<Line<'static>> = Vec::new();

    // Tab bar: the questions (plus the confirm page) are the navigation
    // targets. A settled panel has nothing to submit — no Submit tab.
    lines.push(ask_tab_bar(panel, palette));
    lines.push(Line::from(""));

    if panel.finished.is_some() {
        settled_lines(panel, palette, width, &mut lines);
        lines.push(Line::from(""));
        return lines;
    }

    if panel.on_confirm_page() {
        lines.push(Line::from(Span::styled(
            "Submit your answers?",
            Style::default()
                .fg(palette.accent)
                .add_modifier(Modifier::BOLD),
        )));
        lines.push(Line::from(""));
        confirm_rows(panel, palette, width, &mut lines);
    } else {
        let qi = panel.current;
        let q = &panel.questions[qi];
        let md_width = Some(width.saturating_sub(2));
        lines.extend(render_markdown_with_width(&q.question, md_width, palette));
        if q.multi_select {
            lines.push(Line::from(Span::styled(
                "(Select all that apply)",
                Style::default().fg(palette.dim),
            )));
        }
        lines.push(Line::from(""));
        option_rows(panel, palette, width, &mut lines);
    }
    lines.push(Line::from(""));
    lines.push(footer(&footer_hint(panel, esc_closes_aside), palette));
    lines.push(Line::from(""));
    lines
}

// ── Settled record ───────────────────────────────────────────────

/// The Q&A record of a finished ask: one block per question (header, question
/// text, the chosen answer), then a one-line verdict for the non-answered ends.
///
/// This is the **only** rendering of a settled ask: the answers come either from
/// the settling event (authoritative, verbatim) or — for the instant between a
/// local submit and that event — from the panel's own answers, so the card does
/// not change shape when the record lands.
fn settled_lines(
    panel: &AskPanel,
    palette: &ThemePalette,
    width: u16,
    lines: &mut Vec<Line<'static>>,
) {
    let answers = settled_answers(panel);
    let md_width = Some(width.saturating_sub(2));
    for (qi, question) in panel.questions.iter().enumerate() {
        lines.push(Line::from(Span::styled(
            question.tab_label().to_string(),
            Style::default()
                .fg(palette.dim)
                .add_modifier(Modifier::BOLD),
        )));
        lines.extend(render_markdown_with_width(
            &question.question,
            md_width,
            palette,
        ));
        if let Some(Some(parts)) = answers.get(qi) {
            for answer in parts {
                let style = if answer == UNANSWERED_PLACEHOLDER {
                    Style::default().fg(palette.dim)
                } else {
                    Style::default()
                };
                lines.push(Line::from(vec![
                    Span::styled("  → ", Style::default().fg(palette.dim)),
                    Span::styled(answer.clone(), style),
                ]));
            }
        }
        lines.push(Line::from(""));
    }

    let verdict = match panel.settled {
        Some(AskEndState::Answered) => None,
        Some(state) => Some((verdict_text(state), verdict_color(state, palette))),
        // Finished locally, its record has not landed yet: render the local end.
        None => match panel.finished {
            Some(PanelFinish::Cancelled) => Some((
                verdict_text(AskEndState::Cancelled),
                verdict_color(AskEndState::Cancelled, palette),
            )),
            _ => None,
        },
    };
    if let Some((text, color)) = verdict {
        lines.push(Line::from(Span::styled(text, Style::default().fg(color))));
    }
}

/// The one-line verdict under a settled card (`answered` has none).
fn verdict_text(state: AskEndState) -> &'static str {
    match state {
        AskEndState::Answered => "",
        AskEndState::Cancelled => "✗ Cancelled — the agent was told you cancelled.",
        AskEndState::Expired => "⏱ No answer — the ask timed out.",
        AskEndState::Interrupted => "✗ Interrupted before an answer.",
    }
}

fn verdict_color(state: AskEndState, palette: &ThemePalette) -> ratatui::style::Color {
    match state {
        AskEndState::Answered | AskEndState::Expired => palette.dim,
        AskEndState::Cancelled | AskEndState::Interrupted => palette.danger,
    }
}

/// Per-question answer lines, in question order (`None` = nothing to show).
///
/// Two sources, one shape: the settling event's `answer`, paired with the
/// questions **exactly as the backend's `ask_user._answer_text` pairs them** —
/// the whole reply is trimmed first, then line *i* ↔ question *i*, tab-label
/// prefix stripped, interior empty lines kept (they hold an index). An `answered`
/// record whose text is empty (or all whitespace) is "answered nothing": every
/// question renders the unanswered placeholder, exactly as the tool reported to
/// the model. While no record has landed, the panel's own answers are used.
/// Each nonblank answer line is rendered as text. A comma may belong to a
/// label or free-text answer, so it cannot identify a choice boundary.
fn settled_answers(panel: &AskPanel) -> Vec<Option<Vec<String>>> {
    match panel.settled {
        Some(AskEndState::Answered) => {
            // `answered` always carries a reply; a null/empty one is "answered
            // nothing" and falls through to the placeholder for every question.
            let answer = panel.answer.as_deref().unwrap_or("").trim();
            let lines = python_splitlines(answer);
            let last = panel.questions.len().saturating_sub(1);
            (0..panel.questions.len())
                .map(|qi| {
                    // Line *i* belongs to question `min(i, n-1)` — the backend's `_answer_text` clamps the
                    // overflow into the **last** question instead of dropping it, so a multi-line reply
                    // must not lose its tail here.
                    let own: &[&str] = if qi == last {
                        lines.get(qi..).unwrap_or_default()
                    } else {
                        lines.get(qi..qi + 1).unwrap_or_default()
                    };
                    if own.is_empty() {
                        // Fewer answer lines than questions (an empty reply
                        // included): the rest went unanswered.
                        return Some(vec![UNANSWERED_PLACEHOLDER.to_string()]);
                    }
                    Some(
                        own.iter()
                            .map(|line| strip_answer_prefix(line, &panel.questions[qi]))
                            .filter(|line| !line.trim().is_empty())
                            .map(str::to_owned)
                            .collect(),
                    )
                })
                .collect()
        }
        Some(AskEndState::Cancelled | AskEndState::Expired | AskEndState::Interrupted) => {
            // The questions stay, the verdict line says how it ended.
            vec![None; panel.questions.len()]
        }
        None => settled_answers_from_panel(panel),
    }
}

/// The answers of a panel that finished locally (Submit / Cancel) and whose
/// `ask_settled` record has not landed yet — same shape as the record's, so the
/// card does not jump when the record arrives.
fn settled_answers_from_panel(panel: &AskPanel) -> Vec<Option<Vec<String>>> {
    let cancelled = panel.finished == Some(PanelFinish::Cancelled);
    (0..panel.questions.len())
        .map(|qi| {
            if cancelled {
                return None;
            }
            Some(match panel.answer_value(qi) {
                Some(answer) => python_splitlines(&answer)
                    .into_iter()
                    .filter(|line| !line.trim().is_empty())
                    .map(str::to_owned)
                    .collect(),
                None => vec![UNANSWERED_PLACEHOLDER.to_string()],
            })
        })
        .collect()
}

/// Split a reply exactly where Python's `str.splitlines()` does.
///
/// The backend pairs the reply with `feedback.strip().splitlines()`, whose break
/// set is wider than Rust's `lines()` (`\r`, `\x0b`, `\x0c`, `\x1c`–`\x1e`,
/// `\u{85}`, `\u{2028}`, `\u{2029}`; `\r\n` counts once). Implementing the same
/// set keeps "line *i* ↔ question *i*" true for replies another client produced.
fn python_splitlines(text: &str) -> Vec<&str> {
    fn is_break(c: char) -> bool {
        matches!(
            c,
            '\n' | '\r'
                | '\u{0b}'
                | '\u{0c}'
                | '\u{1c}'
                | '\u{1d}'
                | '\u{1e}'
                | '\u{85}'
                | '\u{2028}'
                | '\u{2029}'
        )
    }
    let mut out = Vec::new();
    let mut start = 0;
    let mut chars = text.char_indices().peekable();
    while let Some((index, c)) = chars.next() {
        if !is_break(c) {
            continue;
        }
        out.push(&text[start..index]);
        start = index + c.len_utf8();
        if c == '\r' && matches!(chars.peek(), Some((_, '\n'))) {
            let (index, c) = chars.next().expect("peeked");
            start = index + c.len_utf8();
        }
    }
    // Python emits no trailing element for a reply that ends on a break.
    if start < text.len() {
        out.push(&text[start..]);
    }
    out
}

/// Strip one question's reply prefix (`<tab label>: `) from its answer line.
///
/// The tab label is `header`, falling back to `id` — the same string the backend
/// prefixes with (`ask_user._answer_text`: `f"{question.header or question.id}: "`),
/// so a reply pairs the same way on both sides. A line without the prefix is the
/// answer as sent (not every client writes one).
fn strip_answer_prefix<'a>(line: &'a str, question: &AskQuestion) -> &'a str {
    let prefix = format!("{}: ", question.tab_label());
    line.strip_prefix(&prefix).unwrap_or(line)
}

// ── Tab bar ──────────────────────────────────────────────────────

/// `? 配色方案 > 测试项 > Submit` — question tabs + confirm page, windowed.
/// Only rendered in `Question` mode.
fn ask_tab_bar(panel: &AskPanel, palette: &ThemePalette) -> Line<'static> {
    let mut tabs: Vec<Tab> = panel
        .questions
        .iter()
        .enumerate()
        .map(|(i, q)| Tab {
            label: q.tab_label(),
            state: if panel.finished.is_some() {
                TabState::Normal
            } else if i == panel.current {
                TabState::Active
            } else if panel.is_answered(i) {
                TabState::Marked
            } else {
                TabState::Normal
            },
        })
        .collect();
    if panel.finished.is_none() {
        // A finished ask has nothing to submit — the record shows the answers.
        tabs.push(Tab {
            label: "Submit",
            state: if panel.on_confirm_page() {
                TabState::Active
            } else if panel.all_answered() {
                TabState::Marked
            } else {
                TabState::Normal
            },
        });
    }
    // The window follows the active tab; a settled panel's `current` may still be
    // the confirm page, which no longer exists as a tab here — clamp instead of
    // scrolling the whole bar off to a position that renders nothing.
    let active = if panel.finished.is_some() {
        panel.current.min(panel.questions.len().saturating_sub(1))
    } else {
        panel.current
    };
    tab_bar("? ", &tabs, active, palette)
}

// ── Option rows ──────────────────────────────────────────────────

/// Option rows of the current question, windowed (the cursor row stays
/// centered while scrolling), plus the free-form row that always closes them.
fn option_rows(
    panel: &AskPanel,
    palette: &ThemePalette,
    width: u16,
    lines: &mut Vec<Line<'static>>,
) {
    let qi = panel.current;
    let q = &panel.questions[qi];
    let st = &panel.states[qi];
    // Options + the free-form row (always the last cursor row).
    let rows = q.options.len() + 1;
    let range = window_range(st.cursor, rows, PANEL_WINDOW);

    for i in range {
        let is_cursor = st.cursor == i;
        if i < q.options.len() {
            let option = &q.options[i];
            let mut spans = vec![
                cursor_span(is_cursor, palette),
                number_span(i + 1, is_cursor, palette),
            ];
            if q.multi_select {
                spans.push(checkbox_span(st.toggles[i], palette));
            } else {
                spans.push(radio_span(st.selected == Some(i), palette));
            }
            spans.push(label_span(&option.label, is_cursor, palette));
            lines.push(Line::from(spans));
            push_description(
                &option.description,
                palette,
                width,
                lines,
                OPTION_DESC_INDENT,
            );
        } else {
            custom_row(st, q.options.len(), palette, width, lines);
        }
    }
}

/// The free-form row (always the last row of a question): placeholder,
/// committed text, kept draft, or the inline editor.
fn custom_row(
    st: &QuestionState,
    custom_idx: usize,
    palette: &ThemePalette,
    width: u16,
    lines: &mut Vec<Line<'static>>,
) {
    let is_cursor = st.cursor == custom_idx;
    let mut spans = vec![
        cursor_span(is_cursor, palette),
        number_span(custom_idx + 1, is_cursor, palette),
    ];
    if st.editing {
        // Reserve the cursor/number columns plus the label prefix — editor
        // text must not push the row beyond the panel width.
        let used = 2 + 3 + "Type Something: ".chars().count();
        spans.push(Span::styled(
            "Type Something: ",
            label_style(is_cursor, palette),
        ));
        let budget = (width as usize).saturating_sub(used);
        spans.extend(edit_spans(&st.draft, st.edit_cursor, palette, budget));
        lines.push(Line::from(spans));
    } else if let Some(text) = st.custom.as_deref() {
        spans.push(Span::styled(
            "Type Something: ",
            label_style(is_cursor, palette),
        ));
        spans.push(Span::styled(
            text.to_string(),
            label_style(is_cursor, palette),
        ));
        lines.push(Line::from(spans));
    } else if !st.draft.trim().is_empty() {
        // Kept draft (editor left via ↑/↓) — uncommitted but visible.
        spans.push(Span::styled(
            "Type Something: ",
            label_style(is_cursor, palette),
        ));
        spans.push(Span::styled(
            st.draft.clone(),
            Style::default().fg(palette.dim),
        ));
        lines.push(Line::from(spans));
    } else {
        spans.push(Span::styled(
            "Type Something",
            label_style(is_cursor, palette),
        ));
        lines.push(Line::from(spans));
        push_description(
            "Enter a custom response",
            palette,
            width,
            lines,
            ROW_DESC_INDENT,
        );
    }
}

// ── Confirm page rows ────────────────────────────────────────────

/// Confirm-page rows: Submit / Cancel.
fn confirm_rows(
    panel: &AskPanel,
    palette: &ThemePalette,
    width: u16,
    lines: &mut Vec<Line<'static>>,
) {
    // Unanswered-question warning: the user may still submit (unanswered
    // questions are sent as the placeholder), but never silently.
    let unanswered = panel.unanswered_headers();
    if !unanswered.is_empty() {
        lines.push(Line::from(Span::styled(
            format!(
                "⚠ Unanswered: {} — they will be sent as \"{UNANSWERED_PLACEHOLDER}\"",
                unanswered.join(", ")
            ),
            Style::default().fg(palette.warning),
        )));
        lines.push(Line::from(""));
    }
    const ROWS: [(&str, &str); 2] = [
        ("Submit", "Send the collected answers to the agent."),
        (
            "Cancel",
            "Tell the agent you cancelled — the turn continues.",
        ),
    ];
    for (i, (label, description)) in ROWS.iter().enumerate() {
        let is_cursor = panel.confirm_cursor == i;
        let spans = vec![
            cursor_span(is_cursor, palette),
            number_span(i + 1, is_cursor, palette),
            label_span(label, is_cursor, palette),
        ];
        lines.push(Line::from(spans));
        push_description(description, palette, width, lines, ROW_DESC_INDENT);
    }
}

fn number_span(index: usize, is_cursor: bool, palette: &ThemePalette) -> Span<'static> {
    // Decorative ordinal only — never part of the answer text.
    Span::styled(format!("{index}. "), label_style(is_cursor, palette))
}

fn checkbox_span(checked: bool, palette: &ThemePalette) -> Span<'static> {
    if checked {
        Span::styled("[x] ", Style::default().fg(palette.success))
    } else {
        Span::styled("[ ] ", Style::default().fg(palette.dim))
    }
}

/// Single-select marker: `( )` uncommitted, `(●)` the committed option.
/// Mirrors the multi-select checkbox column.
fn radio_span(selected: bool, palette: &ThemePalette) -> Span<'static> {
    if selected {
        Span::styled("(●) ", Style::default().fg(palette.success))
    } else {
        Span::styled("( ) ", Style::default().fg(palette.dim))
    }
}

fn push_description(
    text: &str,
    palette: &ThemePalette,
    width: u16,
    lines: &mut Vec<Line<'static>>,
    indent: usize,
) {
    if text.trim().is_empty() {
        return;
    }
    let dim = Style::default().fg(palette.dim);
    let indent_str = " ".repeat(indent);
    let avail = (width as usize).saturating_sub(indent);
    for wrapped in wrap_plain(text, avail) {
        lines.push(Line::from(vec![
            Span::raw(indent_str.clone()),
            Span::styled(wrapped, dim),
        ]));
    }
}

/// Inline editor rendering: the buffer window around the cursor, with a
/// reverse-video cursor cell. `max_width` is the space left on the line.
fn edit_spans(
    draft: &str,
    cursor: usize,
    palette: &ThemePalette,
    max_width: usize,
) -> Vec<Span<'static>> {
    if max_width == 0 {
        return Vec::new();
    }
    let chars: Vec<char> = draft.chars().collect();
    let cursor = cursor.min(chars.len());
    let dim = Style::default().fg(palette.dim);

    // Window: extend left while it fits, then right from the cursor cell.
    let mut start = cursor;
    let mut left_width = 0usize;
    while start > 0 {
        let cw = chars[start - 1].width().unwrap_or(0);
        if left_width + cw > max_width.saturating_sub(1) {
            break;
        }
        left_width += cw;
        start -= 1;
    }
    let mut end = (cursor + 1).min(chars.len());
    let mut used = left_width + if cursor < chars.len() { 1 } else { 0 };
    while end < chars.len() {
        let cw = chars[end].width().unwrap_or(0);
        if used + cw > max_width {
            break;
        }
        used += cw;
        end += 1;
    }

    let mut spans: Vec<Span<'static>> = Vec::new();
    if start > 0 {
        spans.push(Span::styled("…", dim));
    }
    if start < cursor {
        spans.push(Span::raw(chars[start..cursor].iter().collect::<String>()));
    }
    let cursor_style = Style::default().add_modifier(Modifier::REVERSED);
    match chars.get(cursor) {
        Some(c) => spans.push(Span::styled(c.to_string(), cursor_style)),
        None => spans.push(Span::styled(" ", cursor_style)),
    }
    if cursor + 1 < end {
        spans.push(Span::raw(chars[cursor + 1..end].iter().collect::<String>()));
    }
    if end < chars.len() {
        spans.push(Span::styled("…", dim));
    }
    spans
}

/// Footer key hints — variant per interaction state.
///
/// 最后那半句说的是 Esc **此刻**做什么：`esc_closes_aside` 为真时（一张 `/btw`
/// 卡片占着它）写 `Esc closes /btw`，不写一句这一步做不到的 `Esc interrupt`。
fn footer_hint(panel: &AskPanel, esc_closes_aside: bool) -> String {
    let keys = if panel.on_confirm_page() {
        "↑↓ select · Enter confirm · ←→ switch"
    } else if panel.editing() {
        "type · Enter confirm · ←→ move cursor · ↑↓ back to list"
    } else if panel.questions[panel.current].multi_select {
        // 措辞分工：↑↓ 只移动光标，选中由 Space/Tab 完成——曾用
        // `↑↓ select` 与 `Space/Tab toggle` 并列，用户误以为光标
        // 移过去即选中，Enter 推进后零作答提交（#112）。
        "↑↓ move · Space/Tab select · Enter next · ←→ switch"
    } else {
        "↑↓ move · Enter next · ←→ switch"
    };
    let esc = if esc_closes_aside {
        "Esc closes /btw"
    } else {
        "Esc interrupt"
    };
    format!("{keys} · {esc}")
}

// ── Helpers ──────────────────────────────────────────────────────

/// Wrap plain text to `max_width` display columns.
///
/// Breaks on whitespace where possible (latin words stay intact) and
/// hard-wraps long tokens char by char (CJK runs have no spaces).
fn wrap_plain(text: &str, max_width: usize) -> Vec<String> {
    let max = max_width.max(1);
    let mut lines: Vec<String> = Vec::new();
    for paragraph in text.split('\n') {
        let mut line = String::new();
        let mut line_width = 0usize;
        for word in paragraph.split_whitespace() {
            let word_width = word.width();
            if word_width <= max {
                if line_width > 0 && line_width + 1 + word_width > max {
                    lines.push(std::mem::take(&mut line));
                    line_width = 0;
                }
                if line_width > 0 {
                    line.push(' ');
                    line_width += 1;
                }
                line.push_str(word);
                line_width += word_width;
            } else {
                if line_width > 0 {
                    lines.push(std::mem::take(&mut line));
                    line_width = 0;
                }
                for ch in word.chars() {
                    let cw = ch.width().unwrap_or(0);
                    if line_width > 0 && line_width + cw > max {
                        lines.push(std::mem::take(&mut line));
                        line_width = 0;
                    }
                    line.push(ch);
                    line_width += cw;
                }
            }
        }
        lines.push(line);
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::{AskOption, AskQuestion};

    fn p() -> ThemePalette {
        ThemePalette::default()
    }

    fn question(id: &str, header: &str, multi: bool, options: &[&str]) -> AskQuestion {
        AskQuestion {
            id: id.into(),
            header: header.into(),
            question: format!("{id}?"),
            multi_select: multi,
            options: options
                .iter()
                .map(|o| AskOption {
                    label: o.to_string(),
                    description: String::new(),
                })
                .collect(),
        }
    }

    fn multi_panel() -> AskPanel {
        AskPanel::new(
            "tc".into(),
            vec![
                {
                    let mut q = question("theme", "配色方案", false, &["浅色主题", "深色主题"]);
                    q.options[0].description = "白色背景、深色文字".into();
                    q
                },
                question("features", "测试项", true, &["多选交互", "代码预览"]),
            ],
        )
    }

    fn text(lines: &[Line<'static>]) -> String {
        lines
            .iter()
            .map(|l| l.to_string())
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn panel_renders_tabs_options_and_free_form_row() {
        let panel = multi_panel();
        let msg = AskMessage::new(panel);
        let out = text(&msg.to_lines(&p(), 80));
        assert!(out.contains("配色方案 > 测试项 > Submit"), "{out}");
        assert!(out.contains("theme?"), "{out}");
        assert!(out.contains("❯ 1. ( ) 浅色主题"), "{out}");
        assert!(out.contains("白色背景、深色文字"), "{out}");
        assert!(out.contains("2. ( ) 深色主题"), "{out}");
        assert!(out.contains("3. Type Something"), "{out}");
        assert!(out.contains("Enter a custom response"), "{out}");
        assert!(out.contains("↑↓ move · Enter next"), "{out}");
        // No synthetic letters anywhere.
        assert!(!out.contains("A."), "{out}");
        assert!(!out.contains("B."), "{out}");
    }

    /// 页脚最后那半句说的是 Esc 此刻做什么：一张 `/btw` 卡片占着 Esc 时写
    /// `Esc closes /btw`，不再写 `Esc interrupt`（其余键位不变）。
    #[test]
    fn the_footer_follows_which_escape_will_do() {
        let mut msg = AskMessage::new(multi_panel());
        let out = text(&msg.to_lines(&p(), 80));
        assert!(
            out.contains("↑↓ move · Enter next · ←→ switch · Esc interrupt"),
            "{out}"
        );
        assert!(!out.contains("Esc closes /btw"), "{out}");

        msg.esc_closes_aside = true;
        let out = text(&msg.to_lines(&p(), 80));
        assert!(
            out.contains("↑↓ move · Enter next · ←→ switch · Esc closes /btw"),
            "{out}"
        );
        assert!(!out.contains("Esc interrupt"), "{out}");
    }

    #[test]
    fn committed_single_select_renders_radio() {
        let mut panel = multi_panel();
        panel.states[0].cursor = 1;
        panel.states[0].selected = Some(1);
        let msg = AskMessage::new(panel);
        let out = text(&msg.to_lines(&p(), 80));
        assert!(out.contains("1. ( ) 浅色主题"), "{out}");
        assert!(out.contains("❯ 2. (●) 深色主题"), "{out}");
    }

    #[test]
    fn multi_select_renders_checkboxes_and_hint() {
        let mut panel = multi_panel();
        panel.current = 1;
        let msg = AskMessage::new(panel);
        let out = text(&msg.to_lines(&p(), 80));
        assert!(out.contains("(Select all that apply)"), "{out}");
        assert!(out.contains("❯ 1. [ ] 多选交互"), "{out}");
        assert!(out.contains("2. [ ] 代码预览"), "{out}");
        assert!(
            out.contains("↑↓ move · Space/Tab select · Enter next"),
            "{out}"
        );
    }

    #[test]
    fn checked_option_renders_marker() {
        let mut panel = multi_panel();
        panel.current = 1;
        panel.states[1].toggles[0] = true;
        let msg = AskMessage::new(panel);
        let out = text(&msg.to_lines(&p(), 80));
        assert!(out.contains("❯ 1. [x] 多选交互"), "{out}");
    }

    #[test]
    fn editing_row_renders_buffer_with_cursor() {
        let mut panel = multi_panel();
        panel.states[0].cursor = 2; // free-form row
        panel.states[0].editing = true;
        panel.states[0].draft = "深色".into();
        panel.states[0].edit_cursor = 1;
        let msg = AskMessage::new(panel);
        let out = text(&msg.to_lines(&p(), 80));
        assert!(out.contains("Type Something: 深色"), "{out}");
        assert!(out.contains("type · Enter confirm"), "{out}");
    }

    #[test]
    fn confirm_page_renders_submit_and_cancel() {
        let mut panel = multi_panel();
        panel.current = 2;
        let msg = AskMessage::new(panel);
        let out = text(&msg.to_lines(&p(), 80));
        assert!(out.contains("Submit your answers?"), "{out}");
        // Both questions unanswered → the warning lists them with the placeholder.
        assert!(
            out.contains(&format!(
                "⚠ Unanswered: 配色方案, 测试项 — they will be sent as \"{UNANSWERED_PLACEHOLDER}\""
            )),
            "{out}"
        );
        assert!(out.contains("❯ 1. Submit"), "{out}");
        assert!(out.contains("2. Cancel"), "{out}");
        assert!(out.contains("↑↓ select · Enter confirm"), "{out}");
    }

    #[test]
    fn confirm_page_hides_warning_when_all_answered() {
        let mut panel = multi_panel();
        panel.states[0].selected = Some(0);
        panel.states[1].toggles[0] = true;
        panel.current = 2;
        let msg = AskMessage::new(panel);
        let out = text(&msg.to_lines(&p(), 80));
        assert!(!out.contains("Unanswered"), "{out}");
    }

    #[test]
    fn submitted_and_settled_answer_lines_preserve_the_reply_text() {
        let repeated = [16, 256, 4096].map(|count| vec!["x"; count].join(", "));
        // The first three paths encode to the same text. The Docs paths differ by an empty field.
        let cases = [
            ("comma label", true, &[0][..], None, "API, UI"),
            ("two choices", true, &[1, 2][..], None, "API, UI"),
            ("free text", true, &[][..], Some("API, UI"), "API, UI"),
            (
                "Docs with gap",
                true,
                &[3][..],
                Some("x, , y"),
                "Docs, x, , y",
            ),
            (
                "Docs without gap",
                true,
                &[3][..],
                Some("x, y"),
                "Docs, x, y",
            ),
            (
                "single-select text",
                false,
                &[][..],
                Some("API, UI"),
                "API, UI",
            ),
            ("unanswered", true, &[][..], None, UNANSWERED_PLACEHOLDER),
            (
                "16 joined fields",
                true,
                &[][..],
                Some(repeated[0].as_str()),
                repeated[0].as_str(),
            ),
            (
                "256 joined fields",
                true,
                &[][..],
                Some(repeated[1].as_str()),
                repeated[1].as_str(),
            ),
            (
                "4096 joined fields",
                true,
                &[][..],
                Some(repeated[2].as_str()),
                repeated[2].as_str(),
            ),
        ];
        let palette = p();
        let mut failures = Vec::new();
        for (name, multi, choices, custom, expected) in cases {
            let fresh_panel = || {
                AskPanel::new(
                    "tc".into(),
                    vec![question(
                        "check",
                        "Check",
                        multi,
                        &["API, UI", "API", "UI", "Docs"],
                    )],
                )
            };
            let mut local = fresh_panel();
            for &choice in choices {
                local.states[0].toggles[choice] = true;
            }
            local.states[0].custom = custom.map(str::to_owned);
            local.finished = Some(PanelFinish::Submitted);
            let reply = local.build_response();
            assert_eq!(reply, format!("Check: {expected}"), "{name}");

            let mut live = local.clone();
            live.settle(AskEndState::Answered, Some(reply.clone()));
            let mut replay = fresh_panel();
            replay.settle(AskEndState::Answered, Some(reply));
            for (phase, panel) in [("local", local), ("live", live), ("replay", replay)] {
                let out = text(&AskMessage::new(panel).to_lines(&palette, 80));
                let answers: Vec<_> = out
                    .lines()
                    .filter_map(|line| line.strip_prefix("  → "))
                    .collect();
                if answers != [expected] {
                    failures.push(format!(
                        "{name} {phase}: {} arrows, expected one exact answer",
                        answers.len()
                    ));
                }
            }
        }
        assert!(failures.is_empty(), "{}", failures.join("\n"));
    }

    #[test]
    fn pasted_line_separator_renders_the_same_before_and_after_settlement() {
        let mut panel = AskPanel::new("tc".into(), vec![question("check", "Check", true, &[])]);
        panel.insert_paste("API, UI\u{2028}Docs, guides");
        panel.handle_key(crossterm::event::KeyEvent::from(
            crossterm::event::KeyCode::Enter,
        ));
        panel.finished = Some(PanelFinish::Submitted);
        let answer = panel.build_response();
        assert_eq!(answer, "Check: API, UI\u{2028}Docs, guides");
        let render = |panel: AskPanel| text(&AskMessage::new(panel).to_lines(&p(), 80));
        let local = render(panel.clone());
        assert!(local.contains("  → API, UI\n  → Docs, guides"), "{local}");
        assert_eq!(local.matches("  → ").count(), 2, "{local}");
        panel.settle(AskEndState::Answered, Some(answer));
        assert_eq!(local, render(panel));
    }

    /// A settled ask renders as a Q&A record: tab bar (no Submit), one block per
    /// question (header, question text, the chosen answers), no footer hints.
    #[test]
    fn settled_panel_renders_the_qa_record() {
        let mut panel = multi_panel();
        // The backend's settled record: `header: answer` lines, one per question,
        // multi-select labels comma-joined (exactly what the panel wrote).
        panel.settle(
            AskEndState::Answered,
            Some("配色方案: 深色主题\n测试项: 多选交互, 代码预览".into()),
        );
        let out = text(&AskMessage::new(panel).to_lines(&p(), 80));

        // Tab bar stays, all Normal, and the Submit tab is gone.
        assert!(out.starts_with("? 配色方案 > 测试项"), "{out}");
        assert!(
            !out.contains("Submit"),
            "a settled ask has nothing to submit: {out}"
        );
        // No footer key hints.
        assert!(!out.contains("↑↓"), "no key hints on a settled card: {out}");
        assert!(!out.contains("Enter next"), "{out}");
        assert!(!out.contains("Space/Tab"), "{out}");
        // One block per question: header, question text, then the answers.
        assert!(out.contains("\n配色方案\ntheme?"), "{out}");
        assert!(out.contains("  → 深色主题"), "{out}");
        assert!(out.contains("\n测试项\nfeatures?"), "{out}");
        assert!(out.contains("  → 多选交互, 代码预览"), "{out}");
        assert_eq!(out.matches("  → ").count(), 2, "{out}");
        assert!(!out.contains("(user did not answer)"), "{out}");
    }

    /// Answers pair with questions **by index** and lose the panel's
    /// `header: ` / `id: ` prefix (the backend's `_answer_text` rule). Questions
    /// past the end of the answer are unanswered; the placeholder is dim.
    #[test]
    fn settled_answers_pair_by_index_and_strip_prefixes() {
        let mut panel = AskPanel::new(
            "tc".into(),
            vec![
                question("theme", "配色方案", false, &["浅色", "深色"]),
                // header empty → the tab label (and the reply prefix) is the id.
                question("features", "", true, &["多选", "预览"]),
                question("name", "名字", false, &[]),
            ],
        );
        panel.settle(
            AskEndState::Answered,
            Some("配色方案: 深色\nfeatures: 多选, 预览".into()),
        );
        let msg = AskMessage::new(panel);
        let out = text(&msg.to_lines(&p(), 80));

        assert!(out.contains("  → 深色"), "{out}");
        assert!(out.contains("  → 多选, 预览"), "{out}");
        assert_eq!(out.matches("  → ").count(), 3, "{out}");
        assert!(
            out.contains("  → (user did not answer)"),
            "a question without an answer line shows the placeholder: {out}"
        );
        assert!(
            !out.contains("配色方案: "),
            "the reply prefix is stripped: {out}"
        );
        assert!(!out.contains("features: "), "{out}");
    }

    /// Empty answer lines keep their index (the backend's `_answer_text` pairing:
    /// line *i* ↔ question *i*, nothing filtered), so a gap in the middle cannot
    /// shift the answers of the questions after it.
    #[test]
    fn empty_answer_lines_keep_their_index() {
        let panel = AskPanel::new(
            "tc".into(),
            vec![
                question("theme", "配色方案", false, &["浅色", "深色"]),
                question("features", "测试项", true, &["多选"]),
                question("name", "名字", false, &[]),
            ],
        );
        for gap in ["", "   "] {
            let mut panel = panel.clone();
            panel.settle(
                AskEndState::Answered,
                Some(format!("配色方案: 深色\n{gap}\n名字: wing")),
            );
            let out = text(&AskMessage::new(panel).to_lines(&p(), 80));
            assert!(out.contains("theme?\n  → 深色"), "{out}");
            assert!(out.contains("features?\n\n名字\nname?\n  → wing"), "{out}");
            assert_eq!(out.matches("  → ").count(), 2, "{out}");
        }
    }

    /// The reply is trimmed before it is split (the backend's `_answer_text`
    /// starts with `strip()`), so a reply that begins with a blank line pairs the
    /// same way it did for the tool: the leading newline is not a question slot.
    #[test]
    fn a_leading_blank_line_does_not_shift_the_answers() {
        let mut panel = multi_panel();
        panel.settle(AskEndState::Answered, Some("\n配色方案: 深色主题".into()));
        let out = text(&AskMessage::new(panel).to_lines(&p(), 80));
        assert!(out.contains("theme?\n  → 深色主题"), "{out}");
        assert!(
            !out.contains("theme?\n  → (user did not answer)"),
            "the blank line must not become question 0's answer: {out}"
        );
    }

    /// A reply with more lines than questions clamps into the **last** question
    /// (the backend's `_answer_text`: line *i* → `questions[min(i, n-1)]`), so the
    /// card renders every line the model actually saw — as multiple `→` lines.
    #[test]
    fn overflow_lines_join_the_last_question() {
        // One question, two lines: `_answer_text` yields "line1\nline2".
        let mut single = AskPanel::new(
            "tc".into(),
            vec![question("flavor", "Flavor", false, &["vanilla"])],
        );
        single.settle(AskEndState::Answered, Some("Flavor: line1\nline2".into()));
        let out = text(&AskMessage::new(single).to_lines(&p(), 80));
        assert!(out.contains("  → line1"), "{out}");
        assert!(
            out.contains("  → line2"),
            "the tail must not be dropped: {out}"
        );

        // Two questions, three lines: the third belongs to question 2 as well —
        // and it is prefix-stripped with **that** question's label, like the
        // backend does.
        let mut pair = AskPanel::new(
            "tc".into(),
            vec![
                question("flavor", "Flavor", false, &["vanilla"]),
                question("size", "Size", false, &["S"]),
            ],
        );
        pair.settle(
            AskEndState::Answered,
            Some("Flavor: line1\nSize: line2\nSize: XL".into()),
        );
        let out = text(&AskMessage::new(pair).to_lines(&p(), 80));
        assert_eq!(out.matches("  → line1").count(), 1, "{out}");
        assert!(out.contains("  → line2"), "{out}");
        assert!(out.contains("  → XL"), "extra line must survive: {out}");
        assert!(!out.contains("→ Size:"), "prefix stripped per line: {out}");
    }

    /// The reply is split where Python's `splitlines()` splits, so a reply with
    /// `\r` / `\u{2028}` breaks pairs the same on both sides.
    #[test]
    fn python_line_breaks_pair_like_the_backend() {
        for separator in ["\r", "\r\n", "\u{2028}"] {
            let mut panel = multi_panel();
            panel.settle(
                AskEndState::Answered,
                Some(format!(
                    "配色方案: 深色{separator}测试项: 多选, 预览: 开启{separator}末行, 原文"
                )),
            );
            let out = text(&AskMessage::new(panel).to_lines(&p(), 80));
            assert!(out.contains("theme?\n  → 深色"), "{out}");
            assert!(
                out.contains("features?\n  → 多选, 预览: 开启\n  → 末行, 原文"),
                "{out}"
            );
            assert_eq!(out.matches("  → ").count(), 3, "{out}");
        }
    }

    /// `answered` with nothing in it is "answered nothing" — the tool reported the
    /// placeholder for every question, so the record shows the same.
    #[test]
    fn an_empty_answered_reply_shows_the_placeholder_for_every_question() {
        for answer in ["", "   ", "\n"] {
            let mut panel = multi_panel();
            panel.settle(AskEndState::Answered, Some(answer.into()));
            let out = text(&AskMessage::new(panel).to_lines(&p(), 80));
            assert_eq!(
                out.matches("  → (user did not answer)").count(),
                2,
                "answer {answer:?}: {out}"
            );
        }
    }

    /// Answer text that carries no known prefix arrives verbatim (a client that
    /// sends a bare answer still renders it).
    #[test]
    fn a_prefix_less_answer_renders_verbatim() {
        let mut panel = multi_panel();
        panel.settle(AskEndState::Answered, Some("浅色主题".into()));
        let out = text(&AskMessage::new(panel).to_lines(&p(), 80));
        assert!(out.contains("  → 浅色主题"), "{out}");
        assert!(out.contains("  → (user did not answer)"), "{out}");
    }

    #[test]
    fn cancelled_settlement_keeps_the_questions_and_explains() {
        let mut panel = multi_panel();
        panel.settle(AskEndState::Cancelled, None);
        let out = text(&AskMessage::new(panel).to_lines(&p(), 80));
        assert!(out.contains("theme?"), "questions stay: {out}");
        assert!(out.contains("features?"), "{out}");
        assert!(
            out.contains("✗ Cancelled — the agent was told you cancelled."),
            "{out}"
        );
        assert!(
            !out.contains("(user did not answer)"),
            "no answer placeholders for a cancelled ask: {out}"
        );
        assert!(!out.contains("Submit"), "{out}");
    }

    #[test]
    fn expired_settlement_reports_the_timeout() {
        let mut panel = multi_panel();
        panel.settle(AskEndState::Expired, None);
        let out = text(&AskMessage::new(panel).to_lines(&p(), 80));
        assert!(out.contains("theme?"), "{out}");
        assert!(out.contains("⏱ No answer — the ask timed out."), "{out}");
        assert!(!out.contains("Cancelled"), "{out}");
    }

    #[test]
    fn interrupted_settlement_reports_the_interrupt() {
        let mut panel = multi_panel();
        panel.settle(AskEndState::Interrupted, None);
        let out = text(&AskMessage::new(panel).to_lines(&p(), 80));
        assert!(out.contains("features?"), "{out}");
        assert!(out.contains("✗ Interrupted before an answer."), "{out}");
    }

    /// The instant between a local submit and the record landing: the card
    /// already renders the record shape, from its own answers — so it does not
    /// change shape when the settlement arrives.
    #[test]
    fn locally_finished_panel_already_renders_the_record_shape() {
        let mut panel = multi_panel();
        panel.states[0].selected = Some(1);
        panel.states[1].toggles[0] = true;
        panel.finished = Some(PanelFinish::Submitted);
        let out = text(&AskMessage::new(panel).to_lines(&p(), 80));
        assert!(out.starts_with("? 配色方案 > 测试项"), "{out}");
        assert!(out.contains("  → 深色主题"), "{out}");
        assert!(out.contains("  → 多选交互"), "{out}");
        assert!(!out.contains("Submit"), "{out}");
        assert!(!out.contains("✓"), "no duplicated summary line: {out}");
    }

    #[test]
    fn cancelled_panel_renders_notice() {
        let mut panel = multi_panel();
        panel.finished = Some(PanelFinish::Cancelled);
        let msg = AskMessage::new(panel);
        let out = text(&msg.to_lines(&p(), 80));
        assert!(out.contains("Cancelled"), "{out}");
    }

    // ── Shared helpers ────────────────────────────────────────────

    #[test]
    fn wrap_plain_breaks_words_and_cjk() {
        assert_eq!(
            wrap_plain("hello world foo", 11),
            vec!["hello world", "foo"]
        );
        assert_eq!(wrap_plain("你好世界", 4), vec!["你好", "世界"]);
        assert_eq!(wrap_plain("a\nb", 10), vec!["a", "b"]);
    }

    #[test]
    fn descriptions_wrap_to_the_panel_width() {
        let mut panel = multi_panel();
        panel.questions[0].options[0].description = "一段比较长的描述文字用于验证换行行为".into();
        let msg = AskMessage::new(panel);
        let out = text(&msg.to_lines(&p(), 20));
        // Description indents under the option label (col 9: cursor+number+radio).
        assert!(out.contains("         一段比较"), "{out}");
    }

    #[test]
    fn long_option_list_scrolls_a_centered_window() {
        // 8 options + free-form row, cursor on the 6th option (index 5): the
        // window centers the cursor → rows 3..8 (m3..m7), no marker glyphs.
        let mut panel = AskPanel::new(
            "tc".into(),
            vec![question(
                "q",
                "Q",
                false,
                &["m0", "m1", "m2", "m3", "m4", "m5", "m6", "m7"],
            )],
        );
        panel.states[0].cursor = 5;
        let msg = AskMessage::new(panel);
        let out = text(&msg.to_lines(&p(), 80));
        for hidden in ["m0", "m1", "m2"] {
            assert!(!out.contains(hidden), "{hidden} above the window: {out}");
        }
        assert!(out.contains("m3") && out.contains("m7"), "window: {out}");
        assert!(out.contains("❯ 6. ( ) m5"), "cursor centered: {out}");
        assert!(
            !out.contains("Type Something"),
            "free-form row is outside the window: {out}"
        );
        assert!(
            !out.contains('‹') && !out.contains('›'),
            "no markers: {out}"
        );
    }
}
