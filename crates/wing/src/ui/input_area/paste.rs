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
        let parts: Vec<&str> = text.split('\n').collect();
        let char_count = text.chars().count();

        // Leave a chip for large pastes — and for ones the draft has no room
        // for.
        let fits = parts.len() - 1 <= self.max_lines.saturating_sub(self.lines.len());
        if parts.len() > 2 || char_count > 200 || !fits {
            self.insert_paste(text.to_owned());
            return;
        }

        if parts.len() == 1 {
            // Single-line paste: insert into the current line.
            model::insert_text(
                &mut self.lines[self.cursor_row],
                &self.chips,
                self.cursor_col,
                parts[0],
            );
            self.cursor_col += parts[0].chars().count();
        } else {
            // Multi-line paste: split the current line and splice the parts
            // in; the text that followed the cursor closes the last one.
            let tail = model::split_off(
                &mut self.lines[self.cursor_row],
                &self.chips,
                self.cursor_col,
            );
            model::insert_text(
                &mut self.lines[self.cursor_row],
                &self.chips,
                self.cursor_col,
                parts[0],
            );

            let mut new_lines: Vec<model::Line> = parts[1..]
                .iter()
                .map(|part| model::text_line(part))
                .collect();
            if let Some(last) = new_lines.last_mut() {
                last.extend(tail);
                model::coalesce(last);
            }
            for (i, line) in new_lines.into_iter().enumerate() {
                self.lines.insert(self.cursor_row + 1 + i, line);
            }

            // Move cursor to end of last inserted line (before the tail text).
            self.cursor_row += parts.len() - 1;
            self.cursor_col = parts.last().unwrap().chars().count();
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
