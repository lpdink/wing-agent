//! Toast — transient notification overlay.
//!
//! Lightweight, self-contained toast component. No external deps, no channels.
//! `App` waits for a timed notification’s deadline and checks expiry before drawing.

use std::time::{Duration, Instant};

use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Color, Style};
use ratatui::symbols::border;
use ratatui::text::{Line, Text};
use ratatui::widgets::{Block, Borders, Clear, Paragraph, Widget, Wrap};
use unicode_width::UnicodeWidthStr;

use crate::config::ThemePalette;
use crate::render::markdown::wrap::wrap_plain_text;

/// Semantic type of a toast message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToastKind {
    Info,
    Warning,
    Error,
}

impl ToastKind {
    /// Border color for this toast kind.
    fn border_color(self, palette: &ThemePalette) -> Color {
        match self {
            Self::Info => palette.accent,
            Self::Warning => palette.warning,
            Self::Error => palette.danger,
        }
    }

    /// Background tint for this toast kind, paired with the palette's
    /// appearance: a dark tint on a light terminal would be the one opaque
    /// block on the screen (and its default foreground would vanish into it).
    fn bg_color(self, palette: &ThemePalette) -> Color {
        match (palette.appearance, self) {
            (crate::config::Appearance::Dark, Self::Info) => Color::Rgb(20, 40, 45),
            (crate::config::Appearance::Dark, Self::Warning) => Color::Rgb(50, 45, 20),
            (crate::config::Appearance::Dark, Self::Error) => Color::Rgb(50, 20, 20),
            (crate::config::Appearance::Light, Self::Info) => Color::Rgb(226, 242, 245),
            (crate::config::Appearance::Light, Self::Warning) => Color::Rgb(250, 243, 215),
            (crate::config::Appearance::Light, Self::Error) => Color::Rgb(252, 228, 226),
        }
    }
}

/// A transient or persistent notification.
///
/// Timed toasts auto-expire after `expires_at`. Persistent toasts remain
/// visible until explicitly cleared via `App::clear_toast()`.
#[derive(Debug, Clone)]
pub struct Toast {
    pub message: String,
    pub kind: ToastKind,
    expires_at: Option<Instant>,
}

impl Toast {
    /// Create an info toast.
    pub fn info(message: impl Into<String>, duration: Duration) -> Self {
        Self::new(message.into(), ToastKind::Info, duration)
    }

    /// Create a warning toast.
    pub fn warning(message: impl Into<String>, duration: Duration) -> Self {
        Self::new(message.into(), ToastKind::Warning, duration)
    }

    /// Create an error toast.
    pub fn error(message: impl Into<String>, duration: Duration) -> Self {
        Self::new(message.into(), ToastKind::Error, duration)
    }

    /// Create a persistent toast that never auto-expires.
    /// Must be explicitly cleared via `App::clear_toast()`.
    pub fn persistent(message: impl Into<String>, kind: ToastKind) -> Self {
        Self {
            message: message.into(),
            kind,
            expires_at: None,
        }
    }

    fn new(message: String, kind: ToastKind, duration: Duration) -> Self {
        Self {
            message,
            kind,
            expires_at: Some(Instant::now() + duration),
        }
    }

    /// Persistent toasts have no deadline and must never arm an expiry timer.
    pub fn deadline(&self) -> Option<Instant> {
        self.expires_at
    }

    pub fn is_expired(&self) -> bool {
        self.expires_at.is_some_and(|at| Instant::now() >= at)
    }
}

/// Maximum toast width (columns).
const MAX_WIDTH: u16 = 50;
/// Minimum terminal width to show toast.
const MIN_TERMINAL_WIDTH: u16 = 20;
/// Horizontal/vertical padding from terminal edge.
const EDGE_PADDING: u16 = 2;

/// Render a toast overlay on the frame.
///
/// Returns the rect that was painted, so callers can drop anything the toast
/// covered (the chat view keeps per-frame link hit boxes — a click on a toast
/// must not open the link underneath it).
pub fn render_toast(
    toast: &Toast,
    area: Rect,
    buf: &mut Buffer,
    palette: &ThemePalette,
) -> Option<Rect> {
    let available_height = area.height.saturating_sub(EDGE_PADDING);
    if toast.is_expired() || area.width < MIN_TERMINAL_WIDTH || available_height == 0 {
        return None;
    }

    let max_width = MAX_WIDTH.min(area.width - EDGE_PADDING);
    let message = toast.message.as_str();
    let content_width = message
        .lines()
        .map(UnicodeWidthStr::width)
        .max()
        .unwrap_or(0);
    let toast_width = content_width.saturating_add(4).min(usize::from(max_width)) as u16;
    let inner_width = toast_width - 2;
    let text = if message.is_ascii() {
        Text::raw(message)
    } else {
        let mut lines = Vec::new();
        for line in message.lines() {
            if !line.is_ascii() && line.width() > usize::from(inner_width) {
                // Ratatui 0.30 can wrap a wide glyph across the right border.
                lines.extend(
                    wrap_plain_text(line, usize::from(inner_width))
                        .into_iter()
                        .map(Line::raw),
                );
            } else {
                lines.push(Line::raw(line));
            }
        }
        Text::from(lines)
    };
    let paragraph = Paragraph::new(text)
        .style(Style::default().fg(palette.text))
        .wrap(Wrap { trim: false });
    let toast_height = paragraph
        .line_count(inner_width)
        .saturating_add(2)
        .min(usize::from(available_height)) as u16;

    // Position: top-right, below status bar.
    let x = area.x + area.width.saturating_sub(toast_width + 1);
    let y = area.y + 1;
    let toast_area = Rect::new(x, y, toast_width, toast_height);

    Clear.render(toast_area, buf);

    let kind = toast.kind;
    let block = Block::default()
        .borders(Borders::ALL)
        .border_set(border::ROUNDED)
        .border_style(Style::default().fg(kind.border_color(palette)))
        .style(Style::default().bg(kind.bg_color(palette)));

    paragraph.block(block).render(toast_area, buf);
    Some(toast_area)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ThemePalette;

    fn p() -> ThemePalette {
        ThemePalette::default()
    }

    /// WCAG contrast ratio between two `Color::Rgb`s.
    fn contrast(a: Color, b: Color) -> f32 {
        let luma = |c: Color| -> f32 {
            let Color::Rgb(r, g, b) = c else {
                panic!("expected hex, got {c:?}");
            };
            let ch = |v: u8| {
                let v = f32::from(v) / 255.0;
                if v <= 0.04045 {
                    v / 12.92
                } else {
                    ((v + 0.055) / 1.055).powf(2.4)
                }
            };
            0.2126 * ch(r) + 0.7152 * ch(g) + 0.0722 * ch(b)
        };
        let (la, lb) = (luma(a), luma(b));
        (la.max(lb) + 0.05) / (la.min(lb) + 0.05)
    }

    #[test]
    fn test_toast_info_constructor() {
        let toast = Toast::info("hello", Duration::from_secs(3));
        assert_eq!(toast.message, "hello");
        assert_eq!(toast.kind, ToastKind::Info);
        assert!(!toast.is_expired());
    }

    #[test]
    fn test_toast_warning_constructor() {
        let toast = Toast::warning("careful", Duration::from_secs(2));
        assert_eq!(toast.message, "careful");
        assert_eq!(toast.kind, ToastKind::Warning);
    }

    #[test]
    fn test_toast_error_constructor() {
        let toast = Toast::error("broke", Duration::from_secs(5));
        assert_eq!(toast.message, "broke");
        assert_eq!(toast.kind, ToastKind::Error);
    }

    #[test]
    fn test_toast_expiry() {
        let toast = Toast::new("gone".into(), ToastKind::Info, Duration::from_millis(0));
        // Zero-duration toast is immediately expired.
        assert!(toast.is_expired());
    }

    #[test]
    fn timed_toast_has_a_fixed_deadline() {
        let before = Instant::now();
        let duration = Duration::from_secs(10);
        let toast = Toast::info("test", duration);
        let deadline = toast.deadline().unwrap();
        assert!((before + duration..=Instant::now() + duration).contains(&deadline));
    }

    #[test]
    fn test_kind_colors() {
        let palette = p();
        assert_eq!(ToastKind::Info.border_color(&palette), palette.accent);
        assert_eq!(ToastKind::Warning.border_color(&palette), palette.warning);
        assert_eq!(ToastKind::Error.border_color(&palette), palette.danger);
    }

    #[test]
    fn test_kind_bg_colors() {
        assert_eq!(ToastKind::Info.bg_color(&p()), Color::Rgb(20, 40, 45));
        assert_eq!(ToastKind::Warning.bg_color(&p()), Color::Rgb(50, 45, 20));
        assert_eq!(ToastKind::Error.bg_color(&p()), Color::Rgb(50, 20, 20));

        // The light palette swaps in light tints (and `text` flips to a dark
        // foreground, so the copy stays readable on them).
        let light = crate::config::ThemePalette::from_config_with_appearance(
            &crate::config::ColorsConfig {
                preset: crate::config::ColorPreset::Light,
                ..Default::default()
            },
            None,
        );
        for kind in [ToastKind::Info, ToastKind::Warning, ToastKind::Error] {
            assert_ne!(kind.bg_color(&p()), kind.bg_color(&light));
            // The body copy sits on the tint: it must clear WCAG 4.5.
            let bg = kind.bg_color(&light);
            assert!(
                contrast(light.text, bg) >= 4.5,
                "{kind:?} toast copy must be readable on its light tint"
            );
        }
    }

    #[test]
    fn render_skips_expired_and_empty_layouts() {
        for (toast, area) in [
            (
                Toast::info("expired", Duration::ZERO),
                Rect::new(0, 0, 80, 24),
            ),
            (
                Toast::persistent("narrow", ToastKind::Info),
                Rect::new(0, 0, 19, 24),
            ),
            (
                Toast::persistent("short", ToastKind::Info),
                Rect::new(0, 0, 80, 2),
            ),
            (
                Toast::persistent("empty", ToastKind::Info),
                Rect::new(0, 0, 80, 0),
            ),
        ] {
            let mut buf = Buffer::empty(area);
            assert_eq!(render_toast(&toast, area, &mut buf, &p()), None);
            assert_eq!(buf, Buffer::empty(area));
        }
    }

    fn body_rows(buf: &Buffer, area: Rect) -> Vec<String> {
        (area.y + 1..area.bottom() - 1)
            .map(|y| {
                let row: String = (area.x + 1..area.right() - 1)
                    .map(|x| buf[(x, y)].symbol())
                    .collect();
                row.trim_end().to_owned()
            })
            .collect()
    }

    #[test]
    fn render_keeps_short_toast_on_one_line() {
        let toast = Toast::info("Chat cleared", Duration::from_secs(3));
        let mut buf = Buffer::empty(Rect::new(0, 0, 80, 24));
        let painted = render_toast(&toast, buf.area, &mut buf, &p()).unwrap();
        assert_eq!(painted, Rect::new(63, 1, 16, 3));
        assert_eq!(body_rows(&buf, painted), ["Chat cleared"]);
    }

    #[test]
    fn render_sizes_hard_lines_by_the_longest_and_clips_to_the_height_cap() {
        let toast = Toast::persistent("Messages: 5\nTokens: 1200", ToastKind::Info);
        let mut full = Buffer::empty(Rect::new(0, 0, 80, 24));
        let painted = render_toast(&toast, full.area, &mut full, &p()).unwrap();
        assert_eq!(painted, Rect::new(63, 1, 16, 4));
        assert_eq!(body_rows(&full, painted), ["Messages: 5", "Tokens: 1200"]);

        let mut short = Buffer::empty(Rect::new(0, 0, 80, 5));
        let painted = render_toast(&toast, short.area, &mut short, &p()).unwrap();
        assert_eq!(painted, Rect::new(63, 1, 16, 3));
        assert_eq!(body_rows(&short, painted), ["Messages: 5"]);
    }

    #[test]
    fn render_measures_actual_word_wrap() {
        let [a, b, c] = ["A".repeat(23), "B".repeat(25), "C".repeat(24)];
        let toast = Toast::persistent(format!("{a} {b} {c}"), ToastKind::Warning);
        let mut buf = Buffer::empty(Rect::new(0, 0, 80, 24));
        let painted = render_toast(&toast, buf.area, &mut buf, &p()).unwrap();
        assert_eq!(painted, Rect::new(29, 1, 50, 5));
        assert_eq!(body_rows(&buf, painted), [a, b, c]);
    }

    #[test]
    fn render_wraps_wide_text_and_long_words_across_explicit_lines() {
        let first = "界".repeat(17);
        let word = "x".repeat(39);
        let toast = Toast::persistent(format!("{first}尾\n{word}\nEND"), ToastKind::Warning);
        let mut buf = Buffer::empty(Rect::new(0, 0, 38, 12));
        let painted = render_toast(&toast, buf.area, &mut buf, &p()).unwrap();
        assert_eq!(painted, Rect::new(1, 1, 36, 7));
        let rows = body_rows(&buf, painted);
        assert_eq!(rows[0].replace(' ', ""), first);
        assert_eq!(rows[1], "尾");
        assert_eq!(rows[2..], ["x".repeat(34), "xxxxx".into(), "END".into()]);
    }

    #[test]
    fn render_wraps_wide_graphemes_before_the_border() {
        let toast = Toast::persistent(format!("title: {}", "界".repeat(21)), ToastKind::Info);
        let before = Buffer::empty(Rect::new(0, 0, 80, 24));
        let mut buf = before.clone();
        let painted = render_toast(&toast, buf.area, &mut buf, &p()).unwrap();
        let updates = before.diff(&buf);
        for row in 2..4 {
            assert!(
                updates
                    .iter()
                    .any(|&(x, y, cell)| { (x, y) == (78, row) && cell.symbol() == "│" }),
                "missing right border update on row {row}: {painted:?}"
            );
        }
        assert_eq!(painted, Rect::new(29, 1, 50, 4));
        let rows = body_rows(&buf, painted);
        assert_eq!(rows.join("").matches('界').count(), 21);
    }

    #[test]
    fn render_clips_long_text_to_the_available_height_and_painted_rect() {
        let toast = Toast::persistent("x".repeat(65_536), ToastKind::Error);
        let mut buf = Buffer::empty(Rect::new(0, 0, 82, 7));
        for cell in &mut buf.content {
            cell.set_symbol(".");
        }
        let before = buf.clone();
        let area = Rect::new(1, 1, 80, 5);
        let palette = p();
        let painted = render_toast(&toast, area, &mut buf, &palette).unwrap();
        assert_eq!(painted, Rect::new(30, 2, 50, 3));
        assert_eq!(body_rows(&buf, painted), ["x".repeat(48)]);
        for y in 0..buf.area.height {
            for x in 0..buf.area.width {
                if painted.contains((x, y).into()) {
                    assert_eq!(buf[(x, y)].bg, toast.kind.bg_color(&palette));
                } else {
                    assert_eq!(buf[(x, y)], before[(x, y)]);
                }
            }
        }
    }

    #[test]
    fn test_persistent_constructor() {
        let toast = Toast::persistent("Reconnecting...", ToastKind::Warning);
        assert_eq!(toast.message, "Reconnecting...");
        assert_eq!(toast.kind, ToastKind::Warning);
        assert_eq!(toast.deadline(), None);
    }

    #[test]
    fn test_persistent_never_expires() {
        let toast = Toast::persistent("forever", ToastKind::Info);
        // Persistent toast never expires regardless of elapsed time.
        assert!(!toast.is_expired());
        std::thread::sleep(Duration::from_millis(10));
        assert!(!toast.is_expired());
    }

    #[test]
    fn test_non_persistent_default() {
        let toast = Toast::info("timed", Duration::from_secs(5));
        assert!(toast.deadline().is_some());
    }
}
