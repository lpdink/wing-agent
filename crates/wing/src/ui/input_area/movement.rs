//! Cursor movement operations for InputArea.

use super::InputArea;
use super::chrome::Chrome;
use super::model;
use super::wrap;

impl InputArea {
    /// Step left: one character, or over a whole chip (a chip is one unit —
    /// the cursor never lands inside one).
    pub(crate) fn move_left(&mut self) {
        self.clear_desired_col();
        if self.cursor_col > 0 {
            self.cursor_col = model::unit_start_before(
                &self.lines[self.cursor_row],
                &self.chips,
                self.cursor_col,
            );
        } else if self.cursor_row > 0 {
            self.cursor_row -= 1;
            self.cursor_col = self.current_line_len();
        }
    }

    /// Step right: one character, or over a whole chip.
    pub(crate) fn move_right(&mut self) {
        self.clear_desired_col();
        let line_len = self.current_line_len();
        if self.cursor_col < line_len {
            self.cursor_col =
                model::unit_end_at(&self.lines[self.cursor_row], &self.chips, self.cursor_col);
        } else if self.cursor_row < self.last_row() {
            self.cursor_row += 1;
            self.cursor_col = 0;
        }
    }

    /// Build visual rows for movement computation (the rendered chrome).
    fn visual_rows(&self, chrome: Chrome) -> Vec<wrap::VisualRow> {
        let text_width = chrome.text_width as usize;
        wrap::build_visual_rows(&self.lines, &self.chips, text_width.max(1))
    }

    /// The column ↑/↓ should aim at: the sticky one if the previous move set
    /// it, otherwise the cursor's own *display* column inside its visual row
    /// (a char index is not a cell — wide characters are two cells wide).
    fn desired_column(&self, vis_rows: &[wrap::VisualRow]) -> usize {
        if let Some(desired) = self.desired_col {
            return desired;
        }
        let (vis_row, _) = wrap::logical_to_visual(vis_rows, self.cursor_row, self.cursor_col);
        let flat = model::flat(&self.lines[self.cursor_row], &self.chips);
        wrap::char_display_offset(
            &flat,
            &vis_rows[vis_row.min(vis_rows.len() - 1)],
            self.cursor_col,
        )
    }

    /// Navigate to a target visual row, resolving the desired column back to a
    /// logical position. A column that lands on a chip resolves to the chip's
    /// leading edge, like the pointer's hit test.
    fn move_to_visual_row(
        &mut self,
        vis_rows: &[wrap::VisualRow],
        target: usize,
        desired: usize,
        text_width: usize,
    ) {
        let row = vis_rows[target];
        let line = &self.lines[row.logical_line];
        let point = model::column_point(line, &self.chips, &row, desired, text_width).point;
        let col = if point == row.char_end
            && vis_rows
                .get(target + 1)
                .is_some_and(|next| next.logical_line == row.logical_line)
        {
            // The continuation owns the wrap boundary, so stay on the last editing unit of this row.
            model::unit_start_before(line, &self.chips, point).max(row.char_start)
        } else {
            point
        };
        self.cursor_row = row.logical_line;
        self.cursor_col = col.min(self.current_line_len());
        self.desired_col = Some(desired);
    }

    pub(crate) fn move_up(&mut self, chrome: Chrome) {
        let vis_rows = self.visual_rows(chrome);
        let (vis_row, _) = wrap::logical_to_visual(&vis_rows, self.cursor_row, self.cursor_col);
        let desired = self.desired_column(&vis_rows);

        if vis_row == 0 {
            return; // At top: no-op.
        }

        self.move_to_visual_row(&vis_rows, vis_row - 1, desired, chrome.text_width as usize);
    }

    pub(crate) fn move_down(&mut self, chrome: Chrome) {
        let vis_rows = self.visual_rows(chrome);
        let (vis_row, _) = wrap::logical_to_visual(&vis_rows, self.cursor_row, self.cursor_col);
        let desired = self.desired_column(&vis_rows);

        if vis_row + 1 >= vis_rows.len() {
            return; // At bottom: no-op.
        }

        self.move_to_visual_row(&vis_rows, vis_row + 1, desired, chrome.text_width as usize);
    }

    pub(crate) fn move_home(&mut self) {
        self.clear_desired_col();
        self.cursor_col = 0;
    }

    pub(crate) fn move_end(&mut self) {
        self.clear_desired_col();
        self.cursor_col = self.current_line_len();
    }

    /// 光标移到**整份草稿**的末尾（最后一行行尾）。
    ///
    /// 与 [`Self::move_end`]（当前行行尾）分开：失败回填把消息接在草稿末尾时，草稿
    /// 可能是多行的，而用户在飞的那几秒里把光标留在了中间某行。
    pub(crate) fn move_draft_end(&mut self) {
        self.clear_desired_col();
        self.cursor_row = self.lines.len() - 1;
        self.cursor_col = self.current_line_len();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

    fn press(input: &mut InputArea, chrome: Chrome, code: KeyCode) {
        input.handle_key(KeyEvent::new(code, KeyModifiers::NONE), chrome);
    }

    #[test]
    fn up_stays_on_the_target_soft_wrapped_row() {
        for width in 6..=96 {
            let chrome = Chrome::for_width(width + 6);
            let width = usize::from(width);
            let mut input = InputArea::new("");
            for len in [2 * width, 2 * width - 1] {
                input.set_text(&"a".repeat(len));
                let rows = input.visual_rows(chrome);
                assert_eq!(input.visual_cursor(&rows), (1, len - width));
                for _ in 0..2 {
                    press(&mut input, chrome, KeyCode::Up);
                    assert_eq!(
                        input.visual_cursor(&rows),
                        (0, width - 1),
                        "width {width}, draft length {len}"
                    );
                }
            }
        }
    }

    #[test]
    fn down_visits_the_first_row_of_the_next_wrapped_line() {
        for width in 6..=96 {
            let chrome = Chrome::for_width(width + 6);
            let width = usize::from(width);
            let mut input = InputArea::new("");
            input.set_text(&format!("{}\n{}", "a".repeat(width), "b".repeat(width + 1)));
            press(&mut input, chrome, KeyCode::Up);
            press(&mut input, chrome, KeyCode::Up);
            press(&mut input, chrome, KeyCode::End);
            let rows = input.visual_rows(chrome);
            assert_eq!(input.visual_cursor(&rows), (0, width));
            for expected in [(1, width - 1), (2, 1), (2, 1)] {
                press(&mut input, chrome, KeyCode::Down);
                assert_eq!(input.visual_cursor(&rows), expected, "width {width}");
            }
        }
    }

    #[test]
    fn vertical_movement_keeps_the_desired_column_across_full_rows() {
        let mut input = InputArea::new("");
        input.set_text("aaaaaabbbbbbcccccc");
        let chrome = Chrome::for_width(12);
        let rows = input.visual_rows(chrome);
        for (key, expected) in [
            (KeyCode::Up, (1, 5)),
            (KeyCode::Up, (0, 5)),
            (KeyCode::Down, (1, 5)),
            (KeyCode::Down, (2, 6)),
        ] {
            press(&mut input, chrome, key);
            assert_eq!(input.visual_cursor(&rows), expected);
        }
    }

    #[test]
    fn up_reaches_the_row_before_a_wide_character_wrap() {
        let mut input = InputArea::new("");
        input.set_text("aaaaa界bbbb");
        let chrome = Chrome::for_width(12);
        let rows = input.visual_rows(chrome);
        assert_eq!(input.visual_cursor(&rows), (1, 5));
        press(&mut input, chrome, KeyCode::Up);
        assert_eq!(input.visual_cursor(&rows), (0, 4));
        press(&mut input, chrome, KeyCode::Down);
        assert_eq!(input.visual_cursor(&rows), (1, 5));
    }

    #[test]
    fn vertical_movement_reaches_empty_rows_and_hard_line_ends() {
        let mut input = InputArea::new("");
        input.set_text("abcdef\n\nuvwxyz");
        let chrome = Chrome::for_width(12);
        let rows = input.visual_rows(chrome);
        for (key, expected) in [
            (KeyCode::Up, (1, 0)),
            (KeyCode::Up, (0, 6)),
            (KeyCode::Down, (1, 0)),
            (KeyCode::Down, (2, 6)),
        ] {
            press(&mut input, chrome, key);
            assert_eq!(input.visual_cursor(&rows), expected);
        }
    }

    #[test]
    fn up_lands_at_the_start_of_a_chip_that_fills_its_row() {
        let mut input = InputArea::new("");
        let paste = "1\n2\n3\n4";
        input.insert_str(paste);
        let label_width = input.text().len();
        let tail = "a".repeat(label_width);
        input.insert_literal(&tail);
        let chrome = Chrome::for_width(label_width as u16 + 6);
        let rows = input.visual_rows(chrome);
        assert_eq!(input.visual_cursor(&rows), (1, label_width));
        press(&mut input, chrome, KeyCode::Up);
        assert_eq!(input.visual_cursor(&rows), (0, 0));
        press(&mut input, chrome, KeyCode::Down);
        assert_eq!(input.visual_cursor(&rows), (1, label_width));
        assert_eq!(input.expand_and_get_text(), format!("{paste}{tail}"));
    }
}
