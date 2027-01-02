//! 内联编辑器渲染。
//!
//! 编辑器是**行内**的：`label  [ buffer<cursor> ]`。缓冲文本的唯一来源是
//! [`EditState::visible_buffer`]（密文形态返回 `•` × 长度）——渲染层没有任何第二条
//! 路径能拿到明文，密文红线因此是**类型系统**的，不是纪律的。
//!
//! 光标反显当前位置的字符。位于末尾或当前字符无法显示时，用一个反显空格。

use ratatui::buffer::CellWidth;
use ratatui::style::Modifier;
use ratatui::style::Style;
use ratatui::text::Line;
use ratatui::text::Span;

use crate::config::ThemePalette;
use crate::shared::panels::settings::EditState;

use super::text::clamp_line;
use super::text::single_row;

const BRACKET_WIDTH: usize = 2;
const MIN_CONTEXT_WITH_BRACKETS: usize = 6;

/// 值列的编辑器片段，按当前显示宽度保留光标及相邻文本。
pub(crate) fn value_spans(
    state: &EditState,
    width: usize,
    palette: &ThemePalette,
) -> Vec<Span<'static>> {
    if width == 0 {
        return Vec::new();
    }
    let dim = Style::default().fg(palette.dim);
    let text = Style::default().fg(palette.text);
    let visible = state.visible_buffer();
    let cursor = visible
        .char_indices()
        .nth(state.cursor())
        .map_or(visible.len(), |(index, _)| index);
    let (left, at_cursor) = visible.split_at(cursor);
    let (current, right) = match at_cursor.chars().next() {
        Some(ch) => (Some(ch), &at_cursor[ch.len_utf8()..]),
        None => (None, ""),
    };
    let current = current.filter(|ch| (1..=width).contains(&char_width(*ch)));
    let cursor_width = current.map_or(1, char_width);
    // 值被截断时，留出三个双宽邻字的位置再画括号。
    let bracketed = width >= cursor_width + BRACKET_WIDTH + MIN_CONTEXT_WITH_BRACKETS
        || width
            >= cursor_width
                + left
                    .chars()
                    .chain(right.chars())
                    .map(char_width)
                    .sum::<usize>()
                + BRACKET_WIDTH;
    let context_width = width - cursor_width - BRACKET_WIDTH * usize::from(bracketed);
    let mut spans = Vec::new();
    if bracketed {
        spans.push(Span::styled("[", dim));
    }

    if state.is_secret() && visible.is_empty() {
        spans.push(cursor_block(palette));
        if context_width > 0 {
            let hint = single_row("输入新密钥（Enter 保留原值不变）", context_width);
            spans.push(Span::styled(hint, dim));
        }
    } else {
        let left_target = left_context_budget(left, current, right, state.cursor(), context_width);
        let mut left_remaining = left_target;
        let mut left_bytes = fit_context(left.chars().rev(), &mut left_remaining);
        let mut remaining = context_width - (left_target - left_remaining);
        let right_bytes = fit_context(right.chars(), &mut remaining);
        left_bytes += fit_context(
            left[..left.len() - left_bytes].chars().rev(),
            &mut remaining,
        );

        spans.extend(text_spans(&left[left.len() - left_bytes..], text));
        spans.push(match current {
            Some(ch) => Span::styled(ch.to_string(), text.add_modifier(Modifier::REVERSED)),
            None => cursor_block(palette),
        });
        spans.extend(text_spans(&right[..right_bytes], text));
    }
    if bracketed {
        spans.push(Span::styled("]", dim));
    }
    spans
}

fn left_context_budget(
    left: &str,
    current: Option<char>,
    right: &str,
    cursor: usize,
    width: usize,
) -> usize {
    let before = nearest_printable(left.chars().rev());
    let after = nearest_printable(right.chars());
    let left_neighbor = before.map_or(0, char_width);
    let right_neighbor = after.map_or(0, char_width);
    let min_left = if left_neighbor <= width {
        left_neighbor
    } else {
        0
    };
    // 只能容纳一侧时，优先显示刚输入的左邻。
    let max_left = width.saturating_sub(right_neighbor).max(min_left);
    let centered = (width / 2).clamp(min_left, max_left);

    // 重复字符滚过窗口时，用一个字宽的位置变化给光标反馈。
    if let Some(ch) = current
        && before == Some(ch)
        && after == Some(ch)
    {
        let step = char_width(ch);
        let lower = centered - centered % step;
        if lower >= min_left && lower + step <= max_left {
            return lower + (cursor.saturating_sub(lower / step) % 2) * step;
        }
    }
    centered
}

fn nearest_printable(mut chars: impl Iterator<Item = char>) -> Option<char> {
    chars.find(|&ch| char_width(ch) > 0)
}

fn char_width(ch: char) -> usize {
    if ch.is_control() {
        return 0;
    }
    usize::from(ch.encode_utf8(&mut [0; 4]).cell_width())
}

fn fit_context(chars: impl Iterator<Item = char>, remaining: &mut usize) -> usize {
    let mut bytes = 0;
    for ch in chars {
        let width = char_width(ch);
        if width > *remaining {
            break;
        }
        *remaining -= width;
        bytes += ch.len_utf8();
    }
    bytes
}

fn text_spans(context: &str, style: Style) -> impl Iterator<Item = Span<'static>> {
    context
        .chars()
        .filter(|&ch| char_width(ch) != 0)
        .map(move |ch| Span::styled(ch.to_string(), style))
}

/// 反显空格 —— 光标块。
fn cursor_block(palette: &ThemePalette) -> Span<'static> {
    Span::styled(
        " ".to_string(),
        Style::default()
            .fg(palette.text)
            .add_modifier(Modifier::REVERSED),
    )
}

/// 校验失败的提示行（`error` 非空时挂在编辑器行的**下一行**）：`↳ <error>`（danger）。
///
/// `column` 是值列（错误挂在方括号底下），但至多退到区域中点 —— 否则窄屏上错误文案会被
/// 截成空串，而「让用户看见错误」正是这一行的全部意义。
pub(crate) fn error_line(
    error: &str,
    column: usize,
    width: usize,
    palette: &ThemePalette,
) -> Line<'static> {
    let danger = Style::default().fg(palette.danger);
    let head = "↳ ";
    let pad = column.min(width / 2).saturating_sub(2);
    let text = single_row(
        error,
        width.saturating_sub(pad + crate::ui::settings::text::display_width(head)),
    );
    clamp_line(
        Line::from(vec![
            Span::raw(" ".repeat(pad)),
            Span::styled(head.to_string(), danger),
            Span::styled(text, danger),
        ]),
        width,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::settings::test_support as fx;
    use crossterm::event::KeyCode;
    use crossterm::event::KeyModifiers;

    fn text_of(spans: &[Span<'static>]) -> String {
        spans.iter().map(|span| span.content.as_ref()).collect()
    }

    fn reversed_count(spans: &[Span<'static>]) -> usize {
        spans
            .iter()
            .filter(|span| span.style.add_modifier.contains(Modifier::REVERSED))
            .count()
    }

    #[test]
    fn the_buffer_is_bracketed_with_the_cursor_reversed() {
        let mut panel = fx::panel();
        fx::open_editor(&mut panel, "base_url");
        let state = panel.edit_state().expect("编辑器开着");
        assert_eq!(state.path(), "providers[0].base_url");
        let spans = value_spans(state, 120, &fx::palette());
        let out = text_of(&spans);
        assert!(out.starts_with("[https://api.example.com"), "{out:?}");
        assert!(out.ends_with(']'), "{out:?}");
        assert_eq!(reversed_count(&spans), 1, "恰好一个光标块：{out:?}");
    }

    #[test]
    fn a_cursor_at_the_end_still_renders_a_block() {
        let mut panel = fx::panel();
        fx::open_editor(&mut panel, "base_url");
        let state = panel.edit_state().expect("编辑器开着");
        let spans = value_spans(state, 120, &fx::palette());
        let block = spans
            .iter()
            .find(|span| span.style.add_modifier.contains(Modifier::REVERSED))
            .expect("光标块");
        assert_eq!(block.content.as_ref(), " ", "末尾光标是一个反显空格");
    }

    #[test]
    fn an_empty_secret_buffer_shows_the_placeholder() {
        let mut panel = fx::panel();
        fx::open_editor(&mut panel, "api_key");
        let state = panel.edit_state().expect("编辑器开着");
        assert!(state.is_secret());
        assert_eq!(state.buffer_len(), 0, "密文编辑器恒从空开始");
        let out = text_of(&value_spans(state, 120, &fx::palette()));
        assert!(out.contains("输入新密钥（Enter 保留原值不变）"), "{out:?}");
    }

    /// `visible_buffer()` 是密文的唯一出口 —— 渲染层只看得到 `•`。
    #[test]
    fn a_secret_buffer_renders_as_bullets_only() {
        let mut panel = fx::panel();
        fx::open_editor(&mut panel, "api_key");
        fx::type_text(&mut panel, "sk-super-secret-value-1234");
        let state = panel.edit_state().expect("编辑器开着");
        assert_eq!(state.buffer_len(), 26);
        let out = text_of(&value_spans(state, 120, &fx::palette()));
        assert!(!out.contains("sk-"), "{out:?}");
        assert!(!out.contains("secret"), "{out:?}");
        assert_eq!(
            out,
            format!("[{} ]", "•".repeat(26)),
            "26 个掩码字符 + 末尾光标块：{out:?}"
        );
    }

    #[test]
    fn zero_to_two_columns_keep_the_best_available_cursor() {
        let mut panel = fx::panel();
        fx::open_editor(&mut panel, "base_url");
        fx::press_with(&mut panel, KeyCode::Char('u'), KeyModifiers::CONTROL);
        fx::type_text(&mut panel, "中e\u{301}末");
        fx::press(&mut panel, KeyCode::Home);
        let palette = fx::palette();
        let state = panel.edit_state().unwrap();
        for (width, expected) in [(0, ""), (1, " "), (2, "中")] {
            let spans = value_spans(state, width, &palette);
            assert_eq!(text_of(&spans), expected);
            assert_eq!(reversed_count(&spans), usize::from(width > 0));
        }
        fx::press(&mut panel, KeyCode::Right);
        fx::press(&mut panel, KeyCode::Right);
        let state = panel.edit_state().unwrap();
        let spans = value_spans(state, 8, &palette);
        assert_eq!(text_of(&spans), "[中e 末]");
        assert_eq!(text_of(&value_spans(state, 7, &palette)), "中e 末");
        assert!(spans.iter().any(
            |span| span.content == " " && span.style.add_modifier.contains(Modifier::REVERSED)
        ));

        fx::press(&mut panel, KeyCode::End);
        let state = panel.edit_state().unwrap();
        assert_eq!(text_of(&value_spans(state, 8, &palette)), "[中e末 ]");
        assert_eq!(text_of(&value_spans(state, 6, &palette)), "中e末 ");
    }

    fn draw_cursor(
        panel: &crate::shared::panels::settings::SettingsPanel,
        width: u16,
    ) -> (u16, ratatui::buffer::Buffer) {
        use ratatui::buffer::Buffer;
        use ratatui::layout::Rect;

        let palette = fx::palette();
        let spans = value_spans(panel.edit_state().unwrap(), usize::from(width), &palette);
        let mut buf = Buffer::empty(Rect::new(0, 0, width, 1));
        buf.set_line(0, 0, &Line::from(spans), width);
        let cursors: Vec<_> = (0..width)
            .filter(|&x| buf[(x, 0)].modifier.contains(Modifier::REVERSED))
            .collect();
        let [cursor] = cursors.as_slice() else {
            panic!("expected one edit cursor, found {cursors:?}");
        };
        (*cursor, buf)
    }

    #[test]
    fn a_narrow_window_shows_wide_characters_inserted_before_the_cursor() {
        let mut panel = fx::panel();
        fx::open_editor(&mut panel, "base_url");
        fx::press(&mut panel, KeyCode::Home);
        for ch in ['中', '文'] {
            fx::press(&mut panel, KeyCode::Char(ch));
            let (cursor, buf) = draw_cursor(&panel, 8);
            assert_eq!(buf[(cursor, 0)].symbol(), "h");
            assert!(
                cursor >= 2,
                "the inserted character should be visible: {buf:?}"
            );
            assert_eq!(buf[(cursor - 2, 0)].symbol(), ch.to_string());
            assert_eq!(buf[(cursor + 1, 0)].symbol(), "t");
        }
    }

    #[test]
    fn a_long_repeated_value_moves_the_rendered_cursor() {
        for (letter, width, cell_width) in [("x", 12, 1), ("中", 8, 2)] {
            let mut panel = fx::panel();
            fx::open_editor(&mut panel, "base_url");
            fx::press_with(&mut panel, KeyCode::Char('u'), KeyModifiers::CONTROL);
            fx::type_text(&mut panel, &letter.repeat(80));
            fx::press(&mut panel, KeyCode::Home);
            let (mut previous, buf) = draw_cursor(&panel, width);
            assert_eq!(buf[(previous, 0)].symbol(), letter);
            for (key, steps) in [(KeyCode::Right, 42), (KeyCode::Left, 20)] {
                for _ in 0..steps {
                    fx::press(&mut panel, key);
                    let (cursor, buf) = draw_cursor(&panel, width);
                    let movement = cursor.abs_diff(previous);
                    assert!(
                        (1..=cell_width).contains(&movement),
                        "{letter} {key:?}: {buf:?}"
                    );
                    assert!(cursor >= cell_width, "expected left neighbor: {buf:?}");
                    assert_eq!(buf[(cursor - cell_width, 0)].symbol(), letter);
                    assert_eq!(buf[(cursor, 0)].symbol(), letter);
                    assert_eq!(buf[(cursor + cell_width, 0)].symbol(), letter);
                    previous = cursor;
                }
            }
        }
    }

    #[test]
    fn a_long_value_scrolls_without_jumping_against_cursor_movement() {
        let mut panel = fx::panel();
        fx::open_editor(&mut panel, "base_url");
        fx::press_with(&mut panel, KeyCode::Char('u'), KeyModifiers::CONTROL);
        let text = "0123456789".repeat(20);
        fx::type_text(&mut panel, &text);
        fx::press(&mut panel, KeyCode::Home);
        let (mut previous, _) = draw_cursor(&panel, 80);
        let mut index = 0;
        for key in [KeyCode::Right, KeyCode::Left] {
            for _ in 0..text.len() - 1 {
                fx::press(&mut panel, key);
                let (cursor, buf) = draw_cursor(&panel, 80);
                if key == KeyCode::Right {
                    index += 1;
                    assert!(
                        (previous..=previous + 1).contains(&cursor),
                        "index {index}, {previous} → {cursor}"
                    );
                } else {
                    index -= 1;
                    assert!(
                        (cursor..=cursor + 1).contains(&previous),
                        "index {index}, {previous} → {cursor}"
                    );
                }
                assert_eq!(buf[(cursor, 0)].symbol(), &text[index..index + 1]);
                previous = cursor;
            }
        }
    }

    #[test]
    fn narrow_secret_windows_keep_masks_and_prioritize_the_cursor() {
        let mut panel = fx::panel();
        fx::open_editor(&mut panel, "api_key");
        let palette = fx::palette();
        let state = panel.edit_state().unwrap();
        assert_eq!(text_of(&value_spans(state, 1, &palette)), " ");
        assert_eq!(text_of(&value_spans(state, 3, &palette)), "[ ]");

        fx::type_text(&mut panel, &"synthetic-placeholder".repeat(6));
        let state = panel.edit_state().unwrap();
        let spans = value_spans(state, 10, &palette);
        assert_eq!(text_of(&spans), "[••••••• ]");
        assert_eq!(reversed_count(&spans), 1);
        fx::press(&mut panel, KeyCode::Left);
        let spans = value_spans(panel.edit_state().unwrap(), 10, &palette);
        assert_eq!(text_of(&spans), "[••••••••]");
        assert!(spans.iter().any(
            |span| span.content == "•" && span.style.add_modifier.contains(Modifier::REVERSED)
        ));
    }

    #[test]
    fn the_error_line_hangs_under_the_value_column_within_the_width() {
        for width in [20usize, 30, 60, 120] {
            let line = error_line("需要一个整数", 40, width, &fx::palette());
            let out = line.to_string();
            assert!(
                unicode_width::UnicodeWidthStr::width(out.as_str()) <= width,
                "width {width}: {out:?}"
            );
            assert!(out.contains('↳'), "{out:?}");
        }
        assert!(
            error_line("需要一个整数", 40, 6, &fx::palette())
                .to_string()
                .contains('↳')
        );
    }

    #[test]
    fn the_error_line_uses_the_danger_register() {
        let line = error_line("需要一个整数", 10, 60, &fx::palette());
        assert!(
            line.spans
                .iter()
                .filter(|span| !span.content.trim().is_empty())
                .all(|span| span.style.fg == Some(fx::palette().danger)),
            "{line:?}"
        );
    }

    #[test]
    fn the_editor_appears_on_its_own_row_after_a_commit_error() {
        // 真实路径：提交非法值 → 编辑器留在原地并带上 error。
        let mut panel = fx::panel();
        fx::goto(&mut panel, "gateway.port");
        fx::press(&mut panel, KeyCode::Enter);
        fx::press_with(&mut panel, KeyCode::Char('u'), KeyModifiers::CONTROL);
        fx::type_text(&mut panel, "abc");
        fx::press(&mut panel, KeyCode::Enter);
        let state = panel.edit_state().expect("校验失败时编辑器不关闭");
        assert_eq!(state.error(), Some("需要一个整数"));
        let out = text_of(&value_spans(state, 120, &fx::palette()));
        assert!(out.contains("abc"), "缓冲还在：{out:?}");
    }
}
