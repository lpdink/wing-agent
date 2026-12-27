//! Word-wrap computation for the input area.
//!
//! Splits logical lines into visual rows based on available display width.
//! Provides bidirectional mapping between logical (row, col) and visual coordinates.
//!
//! A paste chip never wraps: the row breaks *before* it when it no longer
//! fits, so its label is always shown in one piece (a chip wider than the whole
//! row overflows it and is clipped by the widget, like any other over-wide
//! unit — the alternative, breaking inside the label, would tear apart the one
//! thing the chip has to say).

use std::convert::Infallible;
use std::ops::{ControlFlow, Range};

use ratatui::buffer::CellWidth;
use ratatui::style::Style;
use ratatui::text::Span;

use super::helpers::char_to_byte;
use super::model::{Chips, Line, Segment};

/// A visual row — one screen line produced by wrapping a logical line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VisualRow {
    /// Index of the logical line this visual row belongs to.
    pub logical_line: usize,
    /// Start char index within the logical line (inclusive).
    pub char_start: usize,
    /// End char index within the logical line (exclusive).
    pub char_end: usize,
    /// Display width of this visual row.
    pub display_width: usize,
}

/// Build the visual row list from logical lines and available text width.
///
/// `available_width` is the text area width (total width minus prefix).
pub fn build_visual_rows(lines: &[Line], chips: &Chips, available_width: usize) -> Vec<VisualRow> {
    let mut result = Vec::new();
    for (i, line) in lines.iter().enumerate() {
        wrap_line(line, chips, i, available_width, &mut result);
    }
    result
}

/// Visit the display units in a range whose edges are already display unit boundaries.
/// Each text segment is a separate Ratatui span. Chips are single units even if clipped.
fn visit_units<B>(
    line: &[Segment],
    chips: &Chips,
    range: Range<usize>,
    mut visit: impl FnMut(Range<usize>, usize, bool) -> ControlFlow<B>,
) -> ControlFlow<B, usize> {
    let mut segment_start = 0;
    for segment in line {
        if segment_start >= range.end {
            break;
        }
        let label = chips.segment_label(segment);
        let segment_end = segment_start + label.chars().count();
        let start = range.start.max(segment_start);
        let end = range.end.min(segment_end);
        if start < end {
            if matches!(segment, Segment::Text(_)) {
                let from = char_to_byte(label, start - segment_start);
                let to = if end == segment_end {
                    label.len()
                } else {
                    char_to_byte(label, end - segment_start)
                };
                let mut col = start;
                // Ratatui omits controls. Count them separately so model indices still include them.
                for part in label[from..to].split_inclusive(char::is_control) {
                    let span = Span::raw(part);
                    for grapheme in span.styled_graphemes(Style::default()) {
                        let next = col + grapheme.symbol.chars().count();
                        visit(col..next, grapheme.symbol.cell_width().into(), false)?;
                        col = next;
                    }
                    col += usize::from(part.ends_with(char::is_control));
                }
            } else {
                let span = Span::raw(label);
                let width = span
                    .styled_graphemes(Style::default())
                    .map(|g| usize::from(g.symbol.cell_width()))
                    .sum();
                visit(segment_start..segment_end, width, true)?;
            }
        }
        segment_start = segment_end;
    }
    ControlFlow::Continue(segment_start.min(range.end))
}

fn wrap_line(
    line: &[Segment],
    chips: &Chips,
    logical_line: usize,
    max_width: usize,
    out: &mut Vec<VisualRow>,
) {
    let mut char_start = 0;
    let mut display_width = 0;
    let ControlFlow::Continue(char_end) =
        visit_units::<Infallible>(line, chips, 0..usize::MAX, |chars, width, _| {
            // Even an over-wide unit gets a row; zero columns keep the line unwrapped.
            if max_width > 0 && display_width > 0 && width > 0 && display_width + width > max_width
            {
                out.push(VisualRow {
                    logical_line,
                    char_start,
                    char_end: chars.start,
                    display_width,
                });
                char_start = chars.start;
                display_width = 0;
            }
            display_width += width;
            ControlFlow::Continue(())
        });
    out.push(VisualRow {
        logical_line,
        char_start,
        char_end,
        display_width,
    });
}

/// Map logical (row, col) to visual (row, col).
///
/// Returns `(visual_row_index, visual_col)`.
pub fn logical_to_visual(vis_rows: &[VisualRow], log_row: usize, log_col: usize) -> (usize, usize) {
    // Find the visual row that contains log_col within log_row.
    let mut best_vis_row = 0;
    let mut best_vis_col = 0;
    for (vi, vr) in vis_rows.iter().enumerate() {
        if vr.logical_line != log_row {
            continue;
        }
        if log_col >= vr.char_start && (log_col < vr.char_end || vr.char_end == vr.char_start) {
            return (vi, log_col - vr.char_start);
        }
        // Fallback: `log_col == char_end` means the cursor sits exactly at the boundary between two visual rows. We
        // record this position and keep scanning — a next visual row for the same logical line matches above
        // (`log_col == its char_start`) and returns early; if none exists, the recorded "row end" is the answer.
        if log_col == vr.char_end && vr.char_end > vr.char_start {
            best_vis_row = vi;
            best_vis_col = vr.char_end - vr.char_start;
        }
    }
    (best_vis_row, best_vis_col)
}

/// The whole display unit under a column, using absolute char indices in the line.
/// Padding and the hidden part of an over-wide row have no hit.
pub(super) fn unit_at_column(
    line: &[Segment],
    chips: &Chips,
    row: &VisualRow,
    display_col: usize,
    visible_cols: usize,
) -> Option<Range<usize>> {
    if display_col >= visible_cols {
        return None;
    }
    let mut col = 0;
    let hit = visit_units(
        line,
        chips,
        row.char_start..row.char_end,
        |chars, width, chip| {
            col += width;
            if display_col < col {
                // A clipped chip still draws its leading cells, but a partial grapheme is omitted.
                ControlFlow::Break((chip || col <= visible_cols).then_some(chars))
            } else {
                ControlFlow::Continue(())
            }
        },
    );
    hit.break_value().flatten()
}

/// Display column for an absolute char index. An index inside a unit sits at its leading edge.
pub(super) fn char_display_offset(
    line: &[Segment],
    chips: &Chips,
    row: &VisualRow,
    char_col: usize,
) -> usize {
    if char_col >= row.char_end {
        return row.display_width;
    }
    let mut col = 0;
    let _ = visit_units(
        line,
        chips,
        row.char_start..row.char_end,
        |chars, width, _| {
            if chars.end > char_col {
                return ControlFlow::Break(());
            }
            col += width;
            ControlFlow::Continue(())
        },
    );
    col
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::input_area::model;

    fn display_col_to_char(text: &str, row: &VisualRow, col: usize) -> usize {
        unit_at_column(
            &model::text_line(text),
            &Chips::default(),
            row,
            col,
            usize::MAX,
        )
        .map_or(row.char_end, |unit| unit.start)
    }

    fn char_offset(text: &str, row: &VisualRow, col: usize) -> usize {
        char_display_offset(&model::text_line(text), &Chips::default(), row, col)
    }

    fn lines(texts: &[&str]) -> Vec<Line> {
        texts.iter().map(|s| model::text_line(s)).collect()
    }

    /// A bundle with `count` paste payloads of `extra + 1` lines each; chip
    /// `n` (1-based) reads `[Pasted text #n +{extra} lines]`.
    fn chips(extra: usize, count: usize) -> Chips {
        let mut chips = Chips::default();
        for _ in 0..count {
            let payload = (0..=extra)
                .map(|i| format!("l{i}"))
                .collect::<Vec<_>>()
                .join("\n");
            chips.add_paste(payload);
        }
        chips
    }

    /// The label paste chip `number` shows.
    fn chip(chips: &Chips, number: model::PasteNumber) -> &str {
        chips.label(model::ChipId::Paste(number))
    }

    #[test]
    fn test_short_line_no_wrap() {
        let ls = lines(&["hello"]);
        let vis = build_visual_rows(&ls, &Chips::default(), 80);
        assert_eq!(vis.len(), 1);
        assert_eq!(vis[0].logical_line, 0);
        assert_eq!(vis[0].char_start, 0);
        assert_eq!(vis[0].char_end, 5);
        assert_eq!(vis[0].display_width, 5);
    }

    #[test]
    fn test_long_line_wraps() {
        let ls = lines(&["abcdefghij"]); // 10 chars
        let vis = build_visual_rows(&ls, &Chips::default(), 4); // width 4
        assert_eq!(vis.len(), 3); // 4+4+2
        assert_eq!(vis[0].char_end, 4);
        assert_eq!(vis[1].char_start, 4);
        assert_eq!(vis[1].char_end, 8);
        assert_eq!(vis[2].char_start, 8);
        assert_eq!(vis[2].char_end, 10);
    }

    #[test]
    fn test_empty_line() {
        let ls = lines(&[""]);
        let vis = build_visual_rows(&ls, &Chips::default(), 80);
        assert_eq!(vis.len(), 1);
        assert_eq!(vis[0].char_start, 0);
        assert_eq!(vis[0].char_end, 0);
        assert_eq!(vis[0].display_width, 0);
    }

    #[test]
    fn test_cjk_boundary() {
        // "你好世界" = 4 chars × 2 width = 8 display cols
        let ls = lines(&["你好世界"]);
        let vis = build_visual_rows(&ls, &Chips::default(), 5); // width 5: fits 2 CJK chars (4 cols), 3rd would be 6
        assert_eq!(vis.len(), 2);
        assert_eq!(vis[0].char_start, 0);
        assert_eq!(vis[0].char_end, 2); // "你好" = 4 display width
        assert_eq!(vis[0].display_width, 4);
        assert_eq!(vis[1].char_start, 2);
        assert_eq!(vis[1].char_end, 4); // "世界" = 4 display width
    }

    #[test]
    fn graphemes_keep_flat_offsets_at_zero_and_one_column() {
        let lines = lines(&["\u{200b}\t⚠️Z", "e\u{301}"]);
        let chips = Chips::default();
        let zero = build_visual_rows(&lines, &chips, 0);
        assert_eq!(zero.len(), 2);
        assert_eq!(
            (zero[0].char_start, zero[0].char_end, zero[0].display_width),
            (0, 5, 3)
        );
        assert_eq!((zero[1].char_end, zero[1].display_width), (2, 1));
        assert_eq!(unit_at_column(&lines[0], &chips, &zero[0], 0, 0), None);
        assert_eq!(
            unit_at_column(&lines[0], &chips, &zero[0], 0, 3),
            Some(2..4)
        );

        let one = build_visual_rows(&lines, &chips, 1);
        assert_eq!(one.len(), 3);
        assert_eq!(
            (one[0].char_start, one[0].char_end, one[0].display_width),
            (0, 4, 2)
        );
        assert_eq!(unit_at_column(&lines[0], &chips, &one[0], 0, 1), None);
        assert_eq!(unit_at_column(&lines[0], &chips, &one[1], 0, 1), Some(4..5));
        assert_eq!(one[2].logical_line, 1);
        assert_eq!(unit_at_column(&lines[1], &chips, &one[2], 0, 1), Some(0..2));
    }

    #[test]
    fn test_cjk_exact_fit() {
        let ls = lines(&["你好"]);
        let vis = build_visual_rows(&ls, &Chips::default(), 4); // exactly fits "你好"
        assert_eq!(vis.len(), 1);
        assert_eq!(vis[0].char_end, 2);
    }

    #[test]
    fn test_multiple_lines_mixed() {
        let ls = lines(&["short", "abcdefghij", ""]);
        let vis = build_visual_rows(&ls, &Chips::default(), 4);
        // "short" = 5 chars → 2 vis rows (4+1)
        // "abcdefghij" = 10 chars → 3 vis rows (4+4+2)
        // "" = 1 vis row
        assert_eq!(vis.len(), 6);
        assert_eq!(vis[0].logical_line, 0);
        assert_eq!(vis[1].logical_line, 0);
        assert_eq!(vis[2].logical_line, 1);
        assert_eq!(vis[3].logical_line, 1);
        assert_eq!(vis[4].logical_line, 1);
        assert_eq!(vis[5].logical_line, 2);
    }

    // ── Chips ──────────────────────────────────────────

    #[test]
    fn test_a_chip_is_never_split() {
        let chips = chips(4, 1); // chip 1 = "[Pasted text #1 +4 lines]" (25 chars)
        let chip = chip(&chips, 1);
        let mut ls = lines(&["see "]);
        ls[0].push(model::Segment::Paste(1));
        // Width 20: "see " + chip (25 chars) does not fit on one row.
        let vis = build_visual_rows(&ls, &chips, 20);
        assert_eq!(vis.len(), 2, "the chip opens a row of its own");
        assert_eq!(vis[0].char_end, 4, "the text before it keeps the first row");
        assert_eq!(vis[1].char_start, 4);
        assert_eq!(
            vis[1].char_end,
            4 + chip.chars().count(),
            "the row holds the chip whole"
        );
    }

    #[test]
    fn test_a_chip_that_fits_stays_inline() {
        let chips = chips(4, 1);
        let mut ls = lines(&["see "]);
        ls[0].push(model::Segment::Paste(1));
        let vis = build_visual_rows(&ls, &chips, 80);
        assert_eq!(vis.len(), 1, "plenty of room: one row");
        assert_eq!(vis[0].char_end, model::flat_len(&ls[0], &chips));
    }

    #[test]
    fn test_text_after_a_chip_keeps_its_place() {
        let chips = chips(4, 1);
        let mut ls = lines(&["ab"]);
        ls[0].push(model::Segment::Paste(1));
        ls[0].push(model::Segment::Text("cd".into()));
        let chip_len = chip(&chips, 1).chars().count();
        // Width 8: "ab" | chip (clipped) | "cd".
        let vis = build_visual_rows(&ls, &chips, 8);
        assert_eq!(vis.len(), 3);
        assert_eq!((vis[0].char_start, vis[0].char_end), (0, 2));
        assert_eq!((vis[1].char_start, vis[1].char_end), (2, 2 + chip_len));
        assert_eq!(
            (vis[2].char_start, vis[2].char_end),
            (2 + chip_len, 4 + chip_len)
        );
    }

    #[test]
    fn test_an_over_wide_chip_overflows_its_row_and_keeps_going() {
        let chips = chips(9, 1); // "[Pasted text #1 +9 lines]" = 26 chars
        let chip_len = chip(&chips, 1).chars().count();
        let mut ls = lines(&["ab"]);
        ls[0].push(model::Segment::Paste(1));
        ls[0].push(model::Segment::Text("cd".into()));
        // Width 10: the chip cannot fit any row — it gets one of its own (the
        // widget clips it) and the text after it continues below.
        let vis = build_visual_rows(&ls, &chips, 10);
        assert_eq!(vis.len(), 3);
        assert_eq!((vis[1].char_start, vis[1].char_end), (2, 2 + chip_len));
        assert_eq!(vis[1].display_width, chip_len);
        assert_eq!(
            (vis[2].char_start, vis[2].char_end),
            (2 + chip_len, 4 + chip_len)
        );
    }

    #[test]
    fn test_two_chips_do_not_share_a_row_that_does_not_fit_them() {
        let chips = chips(0, 2); // two "[Pasted text #n]" chips (18 chars each)
        let mut ls = lines(&[""]);
        ls[0].push(model::Segment::Paste(1));
        ls[0].push(model::Segment::Text(" ".into()));
        ls[0].push(model::Segment::Paste(2));
        let one = chip(&chips, 1).chars().count();
        // Width 40: 18 + 1 + 18 = 37 fits.
        assert_eq!(build_visual_rows(&ls, &chips, 40).len(), 1);
        // Width 30: the second chip moves to a row of its own.
        let vis = build_visual_rows(&ls, &chips, 30);
        assert_eq!(vis.len(), 2);
        assert_eq!((vis[0].char_start, vis[0].char_end), (0, one + 1));
        assert_eq!((vis[1].char_start, vis[1].char_end), (one + 1, 2 * one + 1));
    }

    // ── logical_to_visual ──────────────────────────────

    #[test]
    fn test_logical_to_visual_basic() {
        let ls = lines(&["abcdefghij"]);
        let vis = build_visual_rows(&ls, &Chips::default(), 4);
        // col 0 → vis row 0, col 0
        assert_eq!(logical_to_visual(&vis, 0, 0), (0, 0));
        // col 3 → vis row 0, col 3
        assert_eq!(logical_to_visual(&vis, 0, 3), (0, 3));
        // col 4 → vis row 1, col 0
        assert_eq!(logical_to_visual(&vis, 0, 4), (1, 0));
        // col 7 → vis row 1, col 3
        assert_eq!(logical_to_visual(&vis, 0, 7), (1, 3));
        // col 9 → vis row 2, col 1
        assert_eq!(logical_to_visual(&vis, 0, 9), (2, 1));
    }

    #[test]
    fn test_logical_to_visual_multi_line() {
        let ls = lines(&["ab", "cdefgh"]);
        let vis = build_visual_rows(&ls, &Chips::default(), 3);
        // "ab" → 1 vis row
        // "cdefgh" → 2 vis rows (3+3)
        assert_eq!(vis.len(), 3);
        // line 1, col 0 → vis row 1, col 0
        assert_eq!(logical_to_visual(&vis, 1, 0), (1, 0));
        // line 1, col 4 → vis row 2, col 1
        assert_eq!(logical_to_visual(&vis, 1, 4), (2, 1));
    }

    // ── Roundtrip ──────────────────────────────────────

    #[test]
    fn test_roundtrip() {
        let ls = lines(&["hello world this is a test"]);
        let flat = model::flat(&ls[0], &Chips::default());
        let vis = build_visual_rows(&ls, &Chips::default(), 10);
        for log_col in 0..flat.chars().count() {
            let (vr, vc) = logical_to_visual(&vis, 0, log_col);
            assert_eq!(
                vis[vr].char_start + vc,
                log_col,
                "roundtrip failed for col {log_col}"
            );
        }
    }

    // ── Display column ↔ char index (pointer mapping) ─────

    #[test]
    fn test_display_col_to_char_ascii_rows() {
        let ls = lines(&["abcdefghij"]);
        let vis = build_visual_rows(&ls, &Chips::default(), 4); // "abcd" | "efgh" | "ij"
        assert_eq!(vis.len(), 3);
        assert_eq!(display_col_to_char("abcdefghij", &vis[0], 0), 0);
        assert_eq!(display_col_to_char("abcdefghij", &vis[0], 3), 3);
        // Past the row's text → the row's end (== the next row's start).
        assert_eq!(display_col_to_char("abcdefghij", &vis[0], 4), 4);
        assert_eq!(display_col_to_char("abcdefghij", &vis[0], 99), 4);
        assert_eq!(display_col_to_char("abcdefghij", &vis[1], 0), 4);
        assert_eq!(display_col_to_char("abcdefghij", &vis[2], 1), 9);
        assert_eq!(display_col_to_char("abcdefghij", &vis[2], 9), 10);
    }

    #[test]
    fn test_display_col_to_char_wide_glyphs() {
        // "你好世界" at width 5 → "你好" (4 cols) | "世界".
        let ls = lines(&["你好世界"]);
        let vis = build_visual_rows(&ls, &Chips::default(), 5);
        assert_eq!(vis.len(), 2);
        // Either cell of a wide character resolves to *before* that character
        // (a char index has no half-cell precision).
        assert_eq!(display_col_to_char("你好世界", &vis[0], 0), 0);
        assert_eq!(display_col_to_char("你好世界", &vis[0], 1), 0);
        assert_eq!(display_col_to_char("你好世界", &vis[0], 2), 1);
        assert_eq!(display_col_to_char("你好世界", &vis[0], 3), 1);
        // Past the row's text → the row's end.
        assert_eq!(display_col_to_char("你好世界", &vis[0], 4), 2);
        // The second visual row starts at char 2.
        assert_eq!(display_col_to_char("你好世界", &vis[1], 2), 3);
    }

    #[test]
    fn test_display_col_to_char_empty_and_chip_rows() {
        let ls = lines(&[""]);
        let vis = build_visual_rows(&ls, &Chips::default(), 10);
        assert_eq!(display_col_to_char("", &vis[0], 0), 0);
        assert_eq!(display_col_to_char("", &vis[0], 5), 0);

        // Every drawn cell of a chip points to the whole chip.
        let chips = chips(4, 1);
        let chip = chip(&chips, 1);
        let ls: Vec<Line> = vec![vec![model::Segment::Paste(1)]];
        let vis = build_visual_rows(&ls, &chips, 40);
        assert_eq!(vis.len(), 1);
        assert_eq!(
            unit_at_column(&ls[0], &chips, &vis[0], 3, 40),
            Some(0..chip.chars().count())
        );
    }

    #[test]
    fn test_char_display_offset_maps_char_ranges_to_cells() {
        // "你好a好你" at width 6 → "你好a" (5 cols) | "好你".
        let ls = lines(&["你好a好你"]);
        let vis = build_visual_rows(&ls, &Chips::default(), 6);
        assert_eq!(vis.len(), 2);
        assert_eq!(vis[0].char_end, 3);
        assert_eq!(char_offset("你好a好你", &vis[0], 0), 0);
        assert_eq!(char_offset("你好a好你", &vis[0], 1), 2);
        assert_eq!(char_offset("你好a好你", &vis[0], 2), 4);
        assert_eq!(char_offset("你好a好你", &vis[0], 3), 5, "row end");
        assert_eq!(char_offset("你好a好你", &vis[0], 99), 5, "clamped");
        assert_eq!(char_offset("你好a好你", &vis[1], 3), 0);
        assert_eq!(char_offset("你好a好你", &vis[1], 4), 2);
        assert_eq!(char_offset("你好a好你", &vis[1], 5), 4);
    }

    #[test]
    fn test_display_col_round_trips_through_char_offsets() {
        let ls = lines(&["你好a好你"]);
        let vis = build_visual_rows(&ls, &Chips::default(), 6);
        for (index, vr) in vis.iter().enumerate() {
            for char_col in vr.char_start..vr.char_end {
                let display = char_offset("你好a好你", vr, char_col);
                assert_eq!(
                    display_col_to_char("你好a好你", &vis[index], display),
                    char_col,
                    "visual row {index}, char {char_col} must round-trip"
                );
            }
        }
    }
}
