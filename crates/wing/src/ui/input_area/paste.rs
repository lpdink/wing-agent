//! Paste operations for InputArea.

use super::InputArea;
use super::model;

impl InputArea {
    /// Insert pasted text at the cursor. CR and CRLF become LF, and trailing
    /// whitespace is trimmed. tmux's default `paste-buffer` sends LF as CR.
    ///
    /// Large pastes (>2 lines or >200 chars) leave a *chip* standing for them
    /// — inserted at the cursor like any other text, so the draft keeps its
    /// line structure and the user keeps typing where they were.
    /// A paste that does not fit the draft's line budget is chipped too: a
    /// chip costs no line, so a paste that cannot be spliced in whole is kept
    /// whole instead of being cut off.
    /// Multi-line paste preserves line structure for small pastes.
    pub fn insert_str(&mut self, s: &str) {
        let mut normalized = String::with_capacity(s.len());
        let mut chars = s.chars().peekable();
        while let Some(c) = chars.next() {
            if c == '\r' {
                chars.next_if_eq(&'\n');
                normalized.push('\n');
            } else {
                normalized.push(c);
            }
        }
        let text = normalized.trim_end();
        if !text.is_empty() {
            self.insert_literal(text);
        }
    }

    /// Insert text verbatim at the cursor, including CR and trailing whitespace.
    /// Text beyond the inline size or line budget is preserved in a paste chip.
    pub(crate) fn insert_literal(&mut self, text: &str) {
        // Keep the fold decision allocation-free: indexing every LF would grow with the paste.
        if text.chars().nth(200).is_some() {
            self.insert_paste(text.to_owned());
            return;
        }

        if let Some((first, second)) = text.split_once('\n') {
            let remaining_lines = self.max_lines.saturating_sub(self.lines.len());
            if remaining_lines == 0 || second.contains('\n') {
                self.insert_paste(text.to_owned());
                return;
            }

            // Move the old suffix to the second line, after the pasted text.
            let tail = model::split_off(
                &mut self.lines[self.cursor_row],
                &self.chips,
                self.cursor_col,
            );
            model::insert_text(
                &mut self.lines[self.cursor_row],
                &self.chips,
                self.cursor_col,
                first,
            );

            let mut line = model::text_line(second);
            line.extend(tail);
            model::coalesce(&mut line);
            self.lines.insert(self.cursor_row + 1, line);
            self.cursor_row += 1;
            self.cursor_col = second.chars().count();
        } else {
            model::insert_text(
                &mut self.lines[self.cursor_row],
                &self.chips,
                self.cursor_col,
                text,
            );
            self.cursor_col += text.chars().count();
        }

        self.clear_desired_col();
    }

    /// Leave a chip in place of `text` (a large paste), at the cursor.
    ///
    /// The chip is *inline*: whatever follows the cursor stays on the same
    /// line and the cursor lands right after the chip, exactly as if the text
    /// had been inserted — the paste never restructures the draft. The payload
    /// is expanded again on submit ([`Self::expand_and_get_text`]); until then
    /// the chip is one atomic unit (see [`model`]).
    pub(crate) fn insert_paste(&mut self, text: String) {
        let number = self.chips.add_paste(text);
        let width = self
            .chips
            .label(model::ChipId::Paste(number))
            .chars()
            .count();
        model::insert_chip(
            &mut self.lines[self.cursor_row],
            &self.chips,
            self.cursor_col,
            model::ChipId::Paste(number),
        );
        self.cursor_col += width;
        self.clear_desired_col();
    }

    /// Return full text with paste chips expanded to their original content.
    ///
    /// Image chips contribute nothing: a picture is not text, and it is
    /// carried by [`SubmitPayload`](super::SubmitPayload) instead — see
    /// [`model::expanded`].
    pub(crate) fn expand_and_get_text(&self) -> String {
        self.lines
            .iter()
            .map(|line| model::expanded(line, &self.chips))
            .collect::<Vec<_>>()
            .join("\n")
    }
}

#[cfg(test)]
mod tests {
    use super::InputArea;

    #[test]
    fn paste_counts_unicode_characters_for_the_inline_limit() {
        for (count, folds) in [(200, false), (201, true)] {
            let text = "字".repeat(count);
            let mut input = InputArea::new("");
            input.insert_str(&text);
            let displayed = if folds { "[Pasted text #1]" } else { &text };
            assert_eq!(input.text(), displayed);
            assert_eq!(input.expand_and_get_text(), text);
        }
    }

    #[test]
    fn two_line_paste_splices_only_when_one_more_line_fits() {
        let mut input = InputArea::with_max_lines(String::new(), 3);
        input.set_text("first\n前后");
        input.move_left();
        input.insert_str("X\nY\n");
        assert_eq!(input.lines(), ["first", "前X", "Y后"]);
        assert_eq!((input.cursor_row, input.cursor_col), (2, 1));

        input.insert_str("字");
        input.insert_str("A\nB");
        assert_eq!(
            input.lines(),
            ["first", "前X", "Y字[Pasted text #1 +1 lines]后"]
        );
        assert_eq!(input.expand_and_get_text(), "first\n前X\nY字A\nB后");
        input.backspace();
        assert_eq!(input.lines(), ["first", "前X", "Y字后"]);
        assert_eq!((input.cursor_row, input.cursor_col), (2, 2));
    }

    #[test]
    fn literal_paste_keeps_empty_end_segments_and_carriage_returns() {
        let mut input = InputArea::new("");
        input.set_text("前后");
        input.move_left();
        input.insert_literal("\nA\r ");
        assert_eq!(input.lines(), ["前", "A\r 后"]);
        assert_eq!((input.cursor_row, input.cursor_col), (1, 3));

        input.insert_literal("B\n");
        assert_eq!(input.lines(), ["前", "A\r B", "后"]);
        assert_eq!((input.cursor_row, input.cursor_col), (2, 0));
    }

    #[test]
    fn paste_normalizes_line_endings_before_folding() {
        for (raw, display, submitted) in [
            ("a\nb", "a\nb", "a\nb"),
            ("a\rb", "a\nb", "a\nb"),
            ("a\r\nb", "a\nb", "a\nb"),
            ("a\r\nb\rc\nd", "[Pasted text #1 +3 lines]", "a\nb\nc\nd"),
            ("a\r\rb", "[Pasted text #1 +2 lines]", "a\n\nb"),
            ("a\r\n\r\nb", "[Pasted text #1 +2 lines]", "a\n\nb"),
            ("a\rb\r", "a\nb", "a\nb"),
            ("a\rb\rc", "[Pasted text #1 +2 lines]", "a\nb\nc"),
            ("a\nb\nc", "[Pasted text #1 +2 lines]", "a\nb\nc"),
            ("a\r\nb\r\nc", "[Pasted text #1 +2 lines]", "a\nb\nc"),
        ] {
            let mut input = InputArea::new("");
            input.insert_str(raw);
            assert_eq!(input.text(), display, "paste {raw:?}");
            assert_eq!(input.submit_payload().text, submitted, "paste {raw:?}");
        }
    }
}
