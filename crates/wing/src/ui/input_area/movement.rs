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
        wrap::char_display_offset(
            &self.lines[self.cursor_row],
            &self.chips,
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
        let point = model::column_point(
            &self.lines[row.logical_line],
            &self.chips,
            &row,
            desired,
            text_width,
        );
        self.cursor_row = row.logical_line;
        self.cursor_col = point.point.min(self.current_line_len());
        self.desired_col = Some(desired);
    }

    fn move_vertically(&mut self, chrome: Chrome, offset: isize) {
        let vis_rows = self.visual_rows(chrome);
        let (vis_row, _) = wrap::logical_to_visual(&vis_rows, self.cursor_row, self.cursor_col);
        let Some(target) = vis_row
            .checked_add_signed(offset)
            .filter(|&row| row < vis_rows.len())
        else {
            return;
        };
        let desired = self.desired_column(&vis_rows);
        let row = vis_rows[target];
        let continued = vis_rows
            .get(target + 1)
            .is_some_and(|next| next.logical_line == row.logical_line);
        let (column, width) = if continued {
            // The next row owns the shared boundary. Aim within this row's last display unit.
            (
                desired.min(row.display_width.saturating_sub(1)),
                row.display_width,
            )
        } else {
            (desired, chrome.text_width as usize)
        };
        self.move_to_visual_row(&vis_rows, target, column, width);
        self.desired_col = Some(desired);
    }

    pub(crate) fn move_up(&mut self, chrome: Chrome) {
        self.move_vertically(chrome, -1);
    }

    pub(crate) fn move_down(&mut self, chrome: Chrome) {
        self.move_vertically(chrome, 1);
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
