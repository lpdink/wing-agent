//! ComposerWidget — renders the composer card in the terminal: the frame, the
//! two rails and the word-wrapped draft.

use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::Style;
use ratatui::text::Line;
use ratatui::text::Span;
use ratatui::widgets::Widget;
use unicode_width::UnicodeWidthStr;

use super::InputArea;
use super::VisualRows;
use super::chrome;
use super::chrome::ActivityRail;
use super::chrome::CardLook;
use super::chrome::Chrome;
use super::chrome::Focus;
use super::chrome::MetaRail;
use super::model;
use super::wrap;
use crate::config::ThemePalette;
use crate::render::markdown::truncate_to_display_width;

/// The composer — the card holding the draft, its activity rail and its meta
/// rail (see [`chrome`] for the shape).
pub struct ComposerWidget<'a> {
    input: &'a mut InputArea,
    palette: &'a ThemePalette,
    /// Top rail content: `None` while no turn is running — the rail then shows
    /// the frame's own state (the empty card's invite, or a plain rule).
    activity: Option<ActivityRail<'a>>,
    meta: MetaRail<'a>,
    /// Whether another layer owns the keyboard (see [`Self::keyboard_held`]).
    keyboard_held: bool,
    /// Whether a `/btw` card sits directly above the card: the top border's two
    /// corners turn into tees (`├`/`┤`), so the card and the composer read as
    /// one block instead of two boxes.
    connected_above: bool,
}

impl<'a> ComposerWidget<'a> {
    pub fn new(
        input: &'a mut InputArea,
        palette: &'a ThemePalette,
        activity: Option<ActivityRail<'a>>,
        meta: MetaRail<'a>,
    ) -> Self {
        Self {
            input,
            palette,
            activity,
            meta,
            keyboard_held: false,
            connected_above: false,
        }
    }

    /// A panel (ask / model picker) owns the keyboard: the draft is frozen
    /// behind it, so the card *ghosts* — the text and the outline go quiet,
    /// nothing promises that typing lands here — instead of looking ready for a
    /// keystroke it will never get.
    pub fn keyboard_held(mut self, held: bool) -> Self {
        self.keyboard_held = held;
        self
    }

    /// A `/btw` card sits directly above (see [`chrome::paint`]'s `connected`).
    pub fn connected_above(mut self, connected: bool) -> Self {
        self.connected_above = connected;
        self
    }
}

impl Widget for ComposerWidget<'_> {
    fn render(self, area: Rect, buf: &mut Buffer) {
        if area.is_empty() {
            self.render_with_rows(area, buf, &[], 0);
            return;
        }
        let mut rows = VisualRows::default();
        let rows = rows.at(self.input, Chrome::of(area));
        let (cursor_row, _) = self.input.visual_cursor(rows);
        self.render_with_rows(area, buf, rows, cursor_row);
    }
}

impl ComposerWidget<'_> {
    pub(crate) fn render_with_rows(
        self,
        area: Rect,
        buf: &mut Buffer,
        vis_rows: &[wrap::VisualRow],
        cursor_row: usize,
    ) {
        // Mouse events between frames hit the last drawn rect, including an empty one.
        self.input.rendered_area = area;
        if area.is_empty() {
            return;
        }

        let chrome = Chrome::of(area);
        let text_area_w = chrome.text_width as usize;
        self.input.update_vertical_scroll(chrome, cursor_row);

        // The one description of what the card is; every register below reads it,
        // so the frame, the caret and the chips cannot drift apart.
        let has_draft = !self.input.is_empty();
        let focus = Focus::of(self.keyboard_held, has_draft);

        // The frame first: the draft is painted into the rows it leaves.
        chrome::paint(
            buf,
            area,
            chrome,
            self.activity.as_ref(),
            &self.meta,
            CardLook {
                focus,
                connected: self.connected_above,
            },
            self.palette,
        );

        // A held draft is not editable right now: it is drawn the way the
        // chat draws text that is not active (dim), so the state is visible
        // without a word of explanation.
        let ghosted = matches!(focus, Focus::Ghost);
        // The body ink of a *draft*. An empty card has no body: its invitation is a hint, so it wears the card's own
        // ink (`chrome::card_ink`) — the same brightness as a draft's text is what made an empty card read as
        // "there is already something here".
        let body_ink = if ghosted {
            self.palette.dim
        } else {
            self.palette.text
        };
        let draft_style = Style::default().fg(body_ink);

        let first_row_y = area.y + chrome.top_row();
        let visible_rows = chrome.text_rows as usize;
        let start_vis = self.input.vertical_scroll;
        let end_vis = (start_vis + visible_rows).min(vis_rows.len());

        for (display_idx, vis_idx) in (start_vis..end_vis).enumerate() {
            let y = first_row_y + display_idx as u16;
            let vr = &vis_rows[vis_idx];

            // The prompt glyph opens the draft — first visual row of the first logical line only. It is the
            // pointer at the place typing lands, so it follows the draft: `accent` while something waits there,
            // the card's own ink while empty (invitation must not look like content), the ghost's `dim` when held.
            if chrome.card && vr.logical_line == 0 && vr.char_start == 0 {
                let ink = match focus {
                    Focus::Draft => self.palette.accent,
                    // 空卡与幽灵态都穿卡自己的墨（`tool_result` / `dim`）：一个来源，
                    // 见 `chrome::card_ink`。
                    quiet => chrome::card_ink(quiet, self.palette),
                };
                buf.set_span(
                    area.x + chrome::PROMPT_X,
                    y,
                    &Span::styled(chrome::PROMPT, Style::default().fg(ink)),
                    2,
                );
            }

            let text_x = area.x + chrome.text_x;

            // Empty first line → show the placeholder, in the card's own ink: it is a sentence that tells you
            // what could go here, not something you wrote. A ghosted card drops it to `dim` with its draft.
            if vr.logical_line == 0 && vr.char_start == 0 && !has_draft {
                let placeholder_w = self.input.placeholder.width();
                let placeholder = if placeholder_w > text_area_w {
                    truncate_to_display_width(&self.input.placeholder, text_area_w)
                } else {
                    self.input.placeholder.clone()
                };
                buf.set_line(
                    text_x,
                    y,
                    &Line::from(Span::styled(
                        placeholder,
                        Style::default().fg(chrome::card_ink(focus, self.palette)),
                    )),
                    chrome.text_width,
                );
                continue;
            }

            // Extract the visual row's runs from the logical line: the text
            // around a chip is drawn as text, the chip as the one *thing* it
            // is — the accent is what tells a paste from typing.
            let runs = model::runs(
                &self.input.lines[vr.logical_line],
                &self.input.chips,
                vr.char_start..vr.char_end,
            );
            if runs.is_empty() {
                continue;
            }
            let chip_style = if ghosted {
                draft_style
            } else {
                Style::default().fg(self.palette.accent)
            };
            let spans: Vec<Span> = runs
                .into_iter()
                .map(|(text, is_chip)| {
                    Span::styled(text, if is_chip { chip_style } else { draft_style })
                })
                .collect();

            buf.set_line(text_x, y, &Line::from(spans), chrome.text_width);
        }
    }
}

/// Get the cursor screen position for external cursor positioning.
///
/// Returns `(x, y)` absolute coordinates.
pub fn cursor_screen_pos(input: &InputArea, area: &Rect) -> (u16, u16) {
    input.cursor_screen_pos(area)
}

#[cfg(test)]
mod tests {
    use ratatui::buffer::Buffer;
    use ratatui::layout::Rect;
    use ratatui::style::Color;

    use super::*;
    use crate::ui::status_bar::TurnUsage;

    /// The two inks the card's first text row opens with.
    struct FirstRow {
        /// The `❯` glyph.
        caret: Option<Color>,
        /// The first cell of the text behind it (placeholder or draft).
        text: Option<Color>,
    }

    /// Render one 60-column card and read the inks of its first text row.
    fn first_row(draft: &str, keyboard_held: bool) -> FirstRow {
        let palette = ThemePalette::default();
        let mut input = InputArea::new("ask anything");
        input.set_text(draft);
        let usage = TurnUsage::default();
        let area = Rect::new(0, 0, 60, 3);
        let mut buf = Buffer::empty(area);
        ComposerWidget::new(&mut input, &palette, None, MetaRail::bare(&usage))
            .keyboard_held(keyboard_held)
            .render(area, &mut buf);
        // The prompt opens the first draft row, right of the card's border; the
        // text starts two cells further right.
        let chrome = Chrome::of(area);
        let y = area.y + chrome.top_row();
        FirstRow {
            caret: buf[(area.x + chrome::PROMPT_X, y)].style().fg,
            text: buf[(area.x + chrome.text_x, y)].style().fg,
        }
    }

    #[test]
    fn narrow_frames_and_caret_agree_on_the_last_cell_after_a_wide_grapheme() {
        let palette = ThemePalette::default();
        let usage = TurnUsage::default();
        for (prefix, symbol) in [(19u16, "⚠️"), (20, "⚠️"), (20, "👩‍💻"), (20, "界")]
        {
            let draft = format!("{}{symbol}Z", "a".repeat(prefix.into()));
            let mut input = InputArea::new("");
            input.set_text(&draft);
            for card_width in [38, 28, 38] {
                let wrapped = card_width == 28 && prefix == 20;
                let area = Rect::new(0, 0, card_width, input.height(card_width));
                let mut buf = Buffer::empty(area);
                ComposerWidget::new(&mut input, &palette, None, MetaRail::bare(&usage))
                    .render(area, &mut buf);
                let (x, y) = input.text_origin();
                assert_eq!(area.height, if wrapped { 4 } else { 3 });
                assert_eq!(buf[(x + prefix, y)].symbol(), symbol);
                assert_eq!(buf[(x + prefix + 1, y)].symbol(), " ");
                let (tail_x, tail_y) = if wrapped {
                    (x, y + 1)
                } else {
                    (x + prefix + 2, y)
                };
                assert_eq!(buf[(tail_x, tail_y)].symbol(), "Z");
                assert_eq!(input.cursor_screen_pos(&area), (tail_x + 1, tail_y));
                assert_eq!(input.text(), draft);
            }
        }
    }

    #[test]
    fn controls_keep_the_draft_offset_without_occupying_drawn_cells() {
        let mut input = InputArea::new("");
        input.set_text("a\tb");
        let palette = ThemePalette::default();
        let usage = TurnUsage::default();
        let area = Rect::new(0, 0, 28, input.height(28));
        let mut buf = Buffer::empty(area);
        ComposerWidget::new(&mut input, &palette, None, MetaRail::bare(&usage))
            .render(area, &mut buf);
        let (x, y) = input.text_origin();
        assert_eq!(buf[(x, y)].symbol(), "a");
        assert_eq!(buf[(x + 1, y)].symbol(), "b");
        assert_eq!(buf[(x + 2, y)].symbol(), " ");
        assert_eq!(input.cursor_screen_pos(&area), (x + 2, y));
        let hit = super::super::pointer::hit(&input, area, x + 1, y).unwrap();
        assert_eq!((hit.point.col, hit.focus.col), (2, 3));
        assert_eq!(input.text(), "a\tb");
    }

    /// The caret is the pointer at the place typing lands, so it follows the
    /// draft: `accent` while a draft waits in the card, the frame's own
    /// `tool_result` while the card is still empty (one register for a card
    /// that has nothing in it), and `dim` when another layer holds the keys.
    #[test]
    fn the_caret_follows_the_draft() {
        let palette = ThemePalette::default();
        assert_eq!(
            first_row("", false).caret,
            Some(palette.tool_result),
            "empty: the caret belongs to the card, not to a draft"
        );
        assert_eq!(
            first_row("hello", false).caret,
            Some(palette.accent),
            "draft: accent"
        );
        for draft in ["", "hello"] {
            assert_eq!(
                first_row(draft, true).caret,
                Some(palette.dim),
                "held keys: dim, with or without a draft ({draft:?})"
            );
        }
    }

    /// The placeholder is a hint, so it wears the hint ink (`tool_result`) —
    /// clearly under the body a draft is written in. That the two differ is the
    /// whole point: an invitation drawn at body brightness reads as content. A
    /// ghosted card drops it to `dim` with everything else.
    #[test]
    fn the_placeholder_is_a_hint_not_the_body() {
        let palette = ThemePalette::default();
        assert_eq!(
            first_row("", false).text,
            Some(palette.tool_result),
            "empty: the invitation is one notch under the body"
        );
        assert_ne!(
            first_row("hello", false).text,
            first_row("", false).text,
            "a draft and the invitation are not the same ink"
        );
        assert_eq!(
            first_row("hello", false).text,
            Some(palette.text),
            "a draft is the body"
        );
        assert_eq!(
            first_row("", true).text,
            Some(palette.dim),
            "held keys: nothing promises this is live"
        );
    }
}
