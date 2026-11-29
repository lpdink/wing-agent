//! 命令行字标。每个终端格用一个四分块字符承载同色的 2×2 像素。

use ratatui::style::{Color, Style};
use ratatui::text::{Line, Span};

use super::art::{WORDMARK_COMPACT, WORDMARK_WIDE};
use crate::config::Appearance;
use crate::ui::shimmer::Rgb;

const QUADRANTS: [char; 16] = [
    ' ', '▘', '▝', '▀', '▖', '▌', '▞', '▛', '▗', '▚', '▐', '▜', '▄', '▙', '▟', '█',
];
const TYPE_AT: [u64; 4] = [95, 235, 380, 520];
const BLINK_AT: [u64; 4] = [680, 840, 1060, 1220];

pub const INTRO_MS: u64 = BLINK_AT[3];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Frame {
    letters: usize,
    cursor_visible: bool,
}

impl Frame {
    pub(super) const SETTLED: Self = Self {
        letters: TYPE_AT.len(),
        cursor_visible: true,
    };

    pub(super) fn at(ms: u64) -> Self {
        Self {
            letters: TYPE_AT.partition_point(|&at| at <= ms),
            cursor_visible: BLINK_AT.partition_point(|&at| at <= ms).is_multiple_of(2),
        }
    }

    fn changes() -> impl Iterator<Item = u64> {
        TYPE_AT.into_iter().chain(BLINK_AT)
    }

    pub(super) fn next_change(ms: u64) -> Option<u64> {
        Self::changes().find(|&at| at > ms)
    }

    pub(super) fn last_change(ms: u64) -> u64 {
        Self::changes()
            .take_while(|&at| at <= ms)
            .last()
            .unwrap_or(0)
    }
}

#[derive(Clone, Copy)]
enum Ink {
    Prompt,
    Text,
    Cursor,
}

impl Ink {
    fn rgb(self, appearance: Appearance) -> Rgb {
        match (self, appearance) {
            (Self::Prompt, Appearance::Dark) => (163, 231, 147),
            (Self::Text, Appearance::Dark) => (237, 242, 226),
            (Self::Cursor, Appearance::Dark) => (199, 255, 174),
            (Self::Prompt, Appearance::Light) => (38, 112, 68),
            (Self::Text, Appearance::Light) => (36, 56, 48),
            (Self::Cursor, Appearance::Light) => (33, 89, 50),
        }
    }

    fn style(self, appearance: Appearance) -> Style {
        let (r, g, b) = self.rgb(appearance);
        Style::default().fg(Color::Rgb(r, g, b))
    }
}

/// 两套字形各自适配其行数预算。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Size {
    Compact,
    Wide,
}

impl Size {
    pub const fn columns(self) -> usize {
        match self {
            Self::Compact => 31,
            Self::Wide => 39,
        }
    }

    pub const fn rows(self) -> usize {
        self.grid().len() / 2
    }

    const fn grid(self) -> &'static [&'static str] {
        match self {
            Self::Compact => &WORDMARK_COMPACT,
            Self::Wide => &WORDMARK_WIDE,
        }
    }

    fn pixel(self, frame: Frame, x: usize, y: usize) -> Option<Ink> {
        let (baseline, stops) = match self {
            Self::Compact => (4, [6, 11, 15, 21, 28]),
            Self::Wide => (8, [8, 15, 21, 28, 35]),
        };
        let start = stops[frame.letters];
        let width = if frame.letters == TYPE_AT.len() {
            self.columns() - start
        } else {
            2
        };
        if frame.cursor_visible && y == baseline && (start..start + width).contains(&(x / 2)) {
            return Some(Ink::Cursor);
        }
        match self.grid()[y].as_bytes().get(x).copied()? {
            b'P' => Some(Ink::Prompt),
            ch if b"wing"[..frame.letters].contains(&ch) => Some(Ink::Text),
            _ => None,
        }
    }

    pub(super) fn lines(self, frame: Frame, appearance: Appearance) -> Vec<Line<'static>> {
        (0..self.rows())
            .map(|y| {
                let mut spans: Vec<Span<'static>> = Vec::new();
                for x in 0..self.columns() {
                    let quadrants = [(0, 0), (1, 0), (0, 1), (1, 1)]
                        .map(|(dx, dy)| self.pixel(frame, x * 2 + dx, y * 2 + dy));
                    let (mask, ink) = quadrants.iter().enumerate().fold(
                        (0, None),
                        |(mask, ink), (bit, &pixel)| match pixel {
                            Some(color) => (mask | (1 << bit), Some(color)),
                            None => (mask, ink),
                        },
                    );
                    let style = ink.map_or_else(Style::default, |ink| ink.style(appearance));
                    let glyph = QUADRANTS[mask];
                    if let Some(span) = spans.last_mut().filter(|span| span.style == style) {
                        span.content.to_mut().push(glyph);
                    } else {
                        spans.push(Span::styled(glyph.to_string(), style));
                    }
                }
                if spans
                    .last()
                    .is_some_and(|span| span.style == Style::default())
                {
                    spans.pop();
                }
                Line::from(spans)
            })
            .collect()
    }

    /// 定格帧的四分格像素坐标，供 SVG 导出器复用。
    pub fn settled_pixels(
        self,
        appearance: Appearance,
    ) -> impl Iterator<Item = (usize, usize, Rgb)> {
        (0..self.grid().len()).flat_map(move |y| {
            (0..self.columns() * 2).filter_map(move |x| {
                self.pixel(Frame::SETTLED, x, y)
                    .map(|ink| (x, y, ink.rgb(appearance)))
            })
        })
    }

    pub(crate) fn settled_lines(self, appearance: Appearance) -> Vec<Line<'static>> {
        self.lines(Frame::SETTLED, appearance)
    }
}

pub(super) fn plain_line(appearance: Appearance) -> Line<'static> {
    Line::from(vec![
        Span::styled("❯ ", Ink::Prompt.style(appearance)),
        Span::styled("wing", Ink::Text.style(appearance)),
        Span::styled("_", Ink::Cursor.style(appearance)),
    ])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::chip::contrast;
    use unicode_width::UnicodeWidthChar;

    #[test]
    fn intro_reveals_four_letters_and_finishes_after_two_blinks() {
        let mut shown = Frame::at(0);
        assert_eq!(shown.letters, 0);
        assert!(shown.cursor_visible);
        let mut now = 0;
        for letters in 1..=4 {
            let at = Frame::next_change(now).expect("next letter");
            assert_eq!(Frame::at(at - 1), shown);
            shown = Frame::at(at);
            assert_eq!(shown.letters, letters);
            assert!(shown.cursor_visible);
            now = at;
        }
        for visible in [false, true, false, true] {
            let at = Frame::next_change(now).expect("next blink");
            assert_eq!(Frame::at(at - 1), shown);
            shown = Frame::at(at);
            assert_eq!(shown.letters, 4);
            assert_eq!(shown.cursor_visible, visible);
            now = at;
        }
        assert_eq!(now, INTRO_MS);
        assert_eq!(shown, Frame::SETTLED);
        assert_eq!(Frame::next_change(now), None);
    }

    #[test]
    fn every_stage_fits_in_single_ink_terminal_cells() {
        assert!(QUADRANTS.iter().all(|glyph| glyph.width() == Some(1)));
        for size in [Size::Compact, Size::Wide] {
            for ms in [0].into_iter().chain(TYPE_AT).chain(BLINK_AT) {
                let frame = Frame::at(ms);
                let lines = size.lines(frame, Appearance::Dark);
                assert_eq!(lines.len(), size.rows());
                let width = lines.iter().map(Line::width).max().unwrap_or(0);
                assert!(width <= size.columns());
                if frame == Frame::SETTLED {
                    assert_eq!(width, size.columns());
                }
                for y in 0..size.rows() {
                    for x in 0..size.columns() {
                        let colors = [(0, 0), (1, 0), (0, 1), (1, 1)]
                            .into_iter()
                            .filter_map(|(dx, dy)| size.pixel(frame, x * 2 + dx, y * 2 + dy))
                            .map(|ink| ink.rgb(Appearance::Dark));
                        // A quadrant cell can emit only one foreground color.
                        assert!(colors.clone().zip(colors.skip(1)).all(|(a, b)| a == b));
                    }
                }
            }
        }
    }

    #[test]
    fn every_typed_letter_renders_all_its_pixels() {
        let ink = Ink::Text.style(Appearance::Dark);
        for size in [Size::Compact, Size::Wide] {
            let mut previous = 0;
            for (letters, ms) in [0].into_iter().chain(TYPE_AT).enumerate() {
                let expected = size
                    .grid()
                    .iter()
                    .flat_map(|row| row.bytes())
                    .filter(|byte| b"wing"[..letters].contains(byte))
                    .count();
                let actual: u32 = size
                    .lines(Frame::at(ms), Appearance::Dark)
                    .iter()
                    .flat_map(|line| &line.spans)
                    .filter(|span| span.style == ink)
                    .flat_map(|span| span.content.chars())
                    .map(|glyph| {
                        QUADRANTS
                            .iter()
                            .position(|&symbol| symbol == glyph)
                            .unwrap()
                            .count_ones()
                    })
                    .sum();
                assert_eq!(
                    actual as usize, expected,
                    "{size:?} after {letters} letters"
                );
                assert!(letters == 0 || actual > previous);
                previous = actual;
            }
        }
    }

    #[test]
    fn both_palettes_are_legible_on_their_page_background() {
        for (appearance, background) in [
            (Appearance::Dark, (45, 48, 64)),
            (Appearance::Light, (247, 246, 242)),
        ] {
            for ink in [Ink::Prompt, Ink::Text, Ink::Cursor] {
                assert!(contrast(ink.rgb(appearance), background) >= 4.5);
            }
        }
    }
}
