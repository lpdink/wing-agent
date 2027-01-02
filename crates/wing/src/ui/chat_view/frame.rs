//! The frame snapshot and the selection face: screen ↔ content mapping, the highlight, and the
//! copy-on-select source.
//!
//! The one thing this module owns is [`FrameSnapshot`] — what the chat band *looked like* in a drawn
//! frame, as row-level graphemes with their cell padding. A selection reads the snapshot for its
//! text and the frame geometry for the pointer mapping / highlight; nothing here decides anything
//! about scrolling.
//!
//! The per-row padding a copy skips is a property of the layout, so it comes from the render walk
//! itself (`ChatView::frame_insets`, recorded while drawing) rather than from a second derivation
//! of the layout here.
//!
//! The buffer walk ([`buffer_row_graphemes`]) is deliberately the *only* way rendered rows are
//! observed: the frame is the authority on what the user saw (links ride inside the cell symbols,
//! wide graphemes occupy two cells, padding rows are recognized here). The pure text maths stays in
//! [`crate::ui::selection`], which knows nothing about ratatui.

use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::Modifier;
use ratatui::style::Style;

use crate::render::markdown::strip_osc8;
use crate::render::renderable::CellContext;
use crate::ui::selection::Grapheme;
use crate::ui::selection::RenderedRow;
use crate::ui::selection::Selection;
use crate::ui::selection::SelectionPoint;
use crate::ui::selection::SelectionRegion;
use crate::ui::selection::extract_text;
use crate::ui::selection::grapheme_width;
use crate::ui::selection::row_span;

use super::{ChatCell, ChatView, PendingMessage};

mod retained;

use retained::PENDING_FRAME_BYTES;
pub(super) use retained::RetainedSelection;

/// Snapshot of the chat band as one frame drew it — the copy-on-select source.
///
/// Copy-on-select is WYSIWYG: the release event lands between frames, so the text has to come from a
/// frame the user was actually looking at. Because the rows were captured out of *that* frame's
/// buffer, the snapshot carries that frame's own coordinates ([`Self::scroll_offset`],
/// [`Self::width`]) rather than borrowing the live geometry — a copy can never mix rows from one
/// frame with the coordinates of another.
///
/// Refreshed only while a drag is in flight (see [`ChatView::capture_visible_rows`]), so an idle app
/// pays nothing. An empty snapshot means "nothing to copy": the release path then produces no
/// clipboard intent and no feedback.
#[derive(Debug, Clone, Default)]
pub(super) struct FrameSnapshot {
    /// Content row shown by `rows[0]` in the captured frame.
    scroll_offset: usize,
    /// Content width of the captured frame (the chat band minus the scrollbar
    /// gutter) — the limit for a selection running to the end of a row.
    width: u16,
    /// Graphemes of every captured screen row, in screen order.
    rows: Vec<RenderedRow>,
}

impl FrameSnapshot {
    /// Capture the chat band out of the frame's buffer.
    ///
    /// `insets[i]` is the left padding (in columns) of the i-th band row, in
    /// row order (see [`ChatView::frame_insets`]); a missing entry means
    /// "no padding".
    fn capture(buf: &Buffer, area: Rect, scroll_offset: usize, insets: &[u16]) -> Self {
        Self {
            scroll_offset,
            width: area.width,
            rows: (area.y..area.bottom())
                .enumerate()
                .map(|(index, row)| RenderedRow {
                    graphemes: buffer_row_graphemes(buf, row, area),
                    inset: insets.get(index).copied().unwrap_or(0),
                })
                .collect(),
        }
    }

    /// Whether the snapshot holds no rows (nothing to copy).
    fn is_empty(&self) -> bool {
        self.rows.is_empty()
    }

    /// The captured row that showed content row `vrow`, if it was on screen.
    fn row(&self, vrow: usize) -> Option<&RenderedRow> {
        self.rows.get(vrow.checked_sub(self.scroll_offset)?)
    }

    fn take_row(&mut self, vrow: usize) -> Option<RenderedRow> {
        self.rows
            .get_mut(vrow.checked_sub(self.scroll_offset)?)
            .map(std::mem::take)
    }

    /// Text of the selected content range, taken from this snapshot.
    ///
    /// `None` when nothing could be extracted (empty / all-blank selection,
    /// or the rows are not part of the snapshot) — in that case there is
    /// nothing to copy and no feedback is shown.
    ///
    /// Rows are bounded by the captured frame's content width (the band minus
    /// the scrollbar gutter), so the copy never picks up the bar's `│` glyph
    /// or the blank columns in front of it.
    fn text(&self, bounds: (SelectionPoint, SelectionPoint)) -> Option<String> {
        extract_text(
            self.rows.as_slice(),
            self.scroll_offset,
            bounds,
            Some(self.width),
        )
    }
}

/// Walk one rendered row of the chat band and return its graphemes.
///
/// The buffer holds what the terminal will show: a wide grapheme stores its
/// symbol in the first cell and leaves `width - 1` filler cells behind it
/// (their symbol reads back as `" "`). Advancing by [`grapheme_width`] — not
/// by one cell — is what keeps text extraction free of phantom spaces and
/// what lets the highlighter paint both cells of a wide character.
pub(super) fn buffer_row_graphemes(buf: &Buffer, row: u16, area: Rect) -> Vec<Grapheme> {
    let mut graphemes = Vec::new();
    let mut x = area.x;
    while x < area.right() {
        // Links ride in the cell symbol (see `inject_osc8`) — measure and copy
        // the *displayed* text, or the URL would inflate the width and leak
        // control characters into the clipboard.
        let symbol = strip_osc8(buf[(x, row)].symbol()).into_owned();
        let width = grapheme_width(&symbol).min(area.right() - x);
        graphemes.push(Grapheme {
            col: x - area.x,
            width,
            symbol,
        });
        x += width;
    }
    graphemes
}

impl ChatView {
    // ── Text selection: content ↔ screen mapping ────────────────────────

    /// Whether a screen position lies inside the chat band of the last frame.
    ///
    /// Used as the "may a drag start here?" test: a press outside the chat
    /// band (status bar, composer, popup) never starts a selection.
    pub fn contains_screen(&self, column: u16, row: u16) -> bool {
        let area = self.geometry.area;
        area.width > 0
            && area.height > 0
            && column >= area.x
            && column < area.right()
            && row >= area.y
            && row < area.bottom()
    }

    /// Map a screen position to a content point, clamping the pointer into the visible band *and*
    /// into the content.
    ///
    /// Clamping (rather than rejecting out-of-band coordinates) is what makes edge drags work: the
    /// pointer may sit on the status bar / composer, yet the selection still ends on the chat band's
    /// first / last visible row — which is also what the edge auto-scroll then scrolls from. The
    /// extra clamp against the content height keeps the coordinates meaningful when the content is
    /// shorter than the band (the blank rows below it are not content).
    pub fn content_point_at(&self, column: u16, row: u16) -> Option<SelectionPoint> {
        let area = self.geometry.area;
        if area.width == 0 || area.height == 0 {
            return None;
        }
        let row = row.clamp(area.y, area.bottom() - 1);
        let column = column.clamp(area.x, area.right() - 1);
        let vrow = self.geometry.scroll_offset + (row - area.y) as usize;
        Some(SelectionPoint::chat(
            vrow.min(self.last_total.saturating_sub(1)),
            column - area.x,
        ))
    }

    /// Screen row that showed content row `vrow` in the last frame
    /// (`None` when it is scrolled out of the visible band).
    ///
    /// Kept for the tests and for the follow-up changes that need to ask where
    /// a content row currently sits (panel-visible checks, scrollbar) —
    /// production code only needs the forward direction today.
    pub fn screen_row_of(&self, vrow: usize) -> Option<u16> {
        let area = self.geometry.area;
        if area.height == 0 {
            return None;
        }
        let offset = vrow.checked_sub(self.geometry.scroll_offset)?;
        if offset >= area.height as usize {
            return None;
        }
        Some(area.y + offset as u16)
    }

    /// Snap a drag focus to the right edge of the grapheme under it.
    ///
    /// The pointer selects the character it rests on (reference behaviour): stopping on `d` copies
    /// through the `d` instead of cutting before it. Uses the last snapshot, which describes exactly
    /// the frame the pointer coordinates were mapped through; rows outside it are left untouched,
    /// and a click never reaches here (no drag event), so "press and release without moving = no
    /// selection" is unaffected.
    ///
    /// # Precondition
    ///
    /// Like [`Self::selected_text`], `point` must come from the frame the snapshot was captured from
    /// (`content_point_at` on that frame's geometry) — the snapshot's own coordinates index its
    /// rows.
    pub fn snap_focus_right(&self, point: SelectionPoint) -> SelectionPoint {
        if self.snapshot.is_empty() {
            // No drag frame has been captured yet — there is no rendered
            // grapheme to snap to.
            return point;
        }
        let Some(row) = self.snapshot.row(point.row) else {
            return point;
        };
        for grapheme in &row.graphemes {
            let end = grapheme.col.saturating_add(grapheme.width);
            if point.col >= grapheme.col && point.col < end {
                return SelectionPoint::chat(point.row, end.max(row.inset));
            }
        }
        point
    }

    // ── Text selection: highlight + copy source ─────────────────────────

    /// Paint the highlight for `bounds` into the frame's buffer.
    ///
    /// A pure overlay: the cell styles coming out of the widget render are merged with `REVERSED`
    /// (`Cell::set_style` keeps fg/bg and only inserts the modifier), so the terminal's underlying
    /// colors survive. Nothing is cleaned up afterwards — the buffer is refilled by the widgets on
    /// the next frame, so a selection that is gone simply is not painted again.
    ///
    /// Clipping uses the chat band of the last frame only; rows outside the band (status bar,
    /// composer, popups) are never touched. Wide graphemes are painted as a whole, so a partially
    /// selected CJK / emoji character is never half-inverted.
    pub fn paint_selection(&self, buf: &mut Buffer, selection: &Selection) {
        let area = self.geometry.area;
        if area.width == 0 || area.height == 0 {
            return;
        }
        // Nothing to paint for a click / released selection (`bounds_in` is
        // only `Some` for a non-empty drag) — and a composer selection never
        // paints into the chat band: each region owns its own bounds.
        let Some(bounds) = selection.bounds_in(SelectionRegion::Chat) else {
            return;
        };
        // Iterate the *band* rows (bounded by the terminal height), not the selection rows: an edge drag can span
        // thousands of content rows while only the visible ones can be painted. The band is this frame's render rect,
        // which stops short of the scrollbar gutter (`ui::scrollbar`), so the highlight cannot reach the bar.
        let width = area.width;
        for row in area.y..area.bottom() {
            let vrow = self.geometry.scroll_offset + (row - area.y) as usize;
            let Some((from, to)) = row_span(bounds, vrow, width) else {
                continue;
            };
            for grapheme in buffer_row_graphemes(buf, row, area) {
                let grapheme_end = grapheme.col.saturating_add(grapheme.width);
                if grapheme_end <= from || grapheme.col >= to {
                    continue;
                }
                for dx in 0..grapheme.width {
                    let cell = &mut buf[(area.x + grapheme.col + dx, row)];
                    cell.set_style(Style::default().add_modifier(Modifier::REVERSED));
                }
            }
        }
    }

    /// Snapshot the visible rows as graphemes — the copy-on-select source.
    ///
    /// Called from the draw pass while a drag is in flight (never on the release itself: the frame
    /// the user was looking at is the authority). Each row also records the columns its cell fills
    /// with *padding*, so the copy can skip the inset a user message draws before its text without
    /// touching indentation that is part of the content.
    ///
    /// The whole snapshot is replaced in one assignment, so a failure between rows could never leave
    /// a half-captured frame behind.
    pub fn capture_visible_rows(&mut self, buf: &Buffer) {
        let area = self.geometry.area;
        if area.width == 0 || area.height == 0 {
            self.snapshot = FrameSnapshot::default();
            return;
        }
        let next =
            FrameSnapshot::capture(buf, area, self.geometry.scroll_offset, &self.frame_insets);
        let previous = std::mem::replace(&mut self.snapshot, next);
        if let Some(selection) = &mut self.retained_selection {
            selection.update(previous, &self.snapshot);
        }
    }

    /// Text of the selected content range, taken from the last snapshot.
    ///
    /// # Precondition
    ///
    /// `bounds` must be content coordinates of the frame the snapshot was captured from — map the
    /// pointer through `content_point_at` on that frame's geometry (which is what `App` does: every
    /// press-active draw captures, so snapshot and geometry always describe the same frame). The
    /// extraction uses the snapshot's own `scroll_offset` / `width`, so rows from another frame would
    /// silently index the wrong lines.
    pub fn selected_text(&self, bounds: (SelectionPoint, SelectionPoint)) -> Option<String> {
        self.snapshot.text(bounds)
    }
}

#[derive(Default)]
pub(super) struct PendingFrame {
    cells: Vec<(String, usize)>,
}

impl PendingFrame {
    fn matching_rows(&self, pending: &[PendingMessage], heights: &[usize]) -> usize {
        self.cells
            .iter()
            .zip(pending)
            .zip(heights)
            .take_while(|(((id, height), pending), measured)| {
                id == &pending.request_id && height == *measured
            })
            .map(|(((_, height), _), _)| *height)
            .sum()
    }

    fn capture(pending: &[PendingMessage], heights: &[usize], mut row: usize) -> Self {
        let mut cells = Vec::new();
        let mut id_bytes = 0_usize;
        for (pending, &height) in pending.iter().zip(heights) {
            let Some(next_id_bytes) = id_bytes.checked_add(pending.request_id.len()) else {
                break;
            };
            if next_id_bytes > PENDING_FRAME_BYTES {
                break;
            }
            cells.push((pending.request_id.clone(), height));
            id_bytes = next_id_bytes;
            if id_bytes + cells.capacity() * std::mem::size_of::<(String, usize)>()
                > PENDING_FRAME_BYTES
            {
                return Self::default();
            }
            if row < height {
                break;
            }
            row -= height;
        }
        Self { cells }
    }
}

pub(crate) struct SelectionFrameCheck {
    area: Rect,
    first: usize,
    last: usize,
    header: usize,
    committed_end: usize,
    pending_row: Option<usize>,
    stable_until: usize,
    single_frame: bool,
}

impl ChatView {
    pub(crate) fn begin_selection_rows(&mut self, anchor: usize) {
        self.snapshot = FrameSnapshot::default();
        self.retained_selection = Some(RetainedSelection::new(anchor));
    }

    pub(crate) fn clear_selection_rows(&mut self) {
        self.snapshot = FrameSnapshot::default();
        self.retained_selection = None;
    }

    pub(crate) fn take_selection_text(
        &mut self,
        bounds: (SelectionPoint, SelectionPoint),
    ) -> Result<Option<String>, ()> {
        let retained = self.retained_selection.take().ok_or(())?;
        if self.snapshot.is_empty() && self.frame_covers(bounds.0.row, bounds.1.row) {
            return Ok(None);
        }
        retained.text(std::mem::take(&mut self.snapshot), bounds)
    }

    pub(crate) fn tick_bash_timers_for_frame(&mut self) {
        let dirty_before_tick = self.cell_heights.dirty_count();
        self.tick_bash_timers();
        self.cell_heights.mark_timer_ticks(dirty_before_tick);
    }

    pub(crate) fn check_selection_frame(
        &mut self,
        area: Rect,
        ctx: &CellContext<'_>,
        first: usize,
        last: usize,
        allow_single_frame: bool,
    ) -> Option<SelectionFrameCheck> {
        let previous_area = self.geometry.area;
        let header = self.header_lines.len();
        if area.is_empty()
            || previous_area.width != area.width
            || previous_area.x != area.x
            || header != self.drawn_header_height
            || !self.cell_heights.matches_context(
                area.width,
                ctx.thinking_mode.expanded(ctx.thinking_expanded),
                ctx.images,
            )
        {
            return None;
        }
        let retained_last = self
            .retained_selection
            .as_ref()
            .and_then(RetainedSelection::last_row);
        let old_screen_last = self
            .geometry
            .scroll_offset
            .checked_add(usize::from(previous_area.height.checked_sub(1)?))?;
        let reused_last = retained_last
            .into_iter()
            .chain(
                self.retained_selection
                    .as_ref()
                    .and_then(|selection| selection.drawn_end),
            )
            .fold(last.min(old_screen_last), usize::max);
        let last = last.max(reused_last);
        let committed_end = header.checked_add(self.cell_heights.total())?;
        let pending_row = reused_last
            .checked_sub(committed_end)
            .filter(|_| reused_last < self.last_total);
        let mut stable_until = self.stable_pending_end(committed_end);
        if last >= self.last_total.max(1)
            || pending_row.is_some_and(|_| reused_last >= stable_until)
        {
            return None;
        }
        let mut single_frame = false;
        let ordinary_change = self.cell_heights.first_unstable_cell(self.cells.len());
        let timer_change = self.cell_heights.first_timer_layout_change(
            &mut self.cells,
            area.width,
            ctx,
            ordinary_change.unwrap_or(usize::MAX),
        );
        let first_unstable = timer_change.or(ordinary_change);
        if let Some(index) = first_unstable {
            let changed =
                header.checked_add(self.cell_heights.start(index.min(self.cell_heights.len())))?;
            stable_until = stable_until.min(changed);
            if changed <= last {
                // An in-view streaming assistant can still use one drawn frame. Never retire its old rows.
                single_frame = allow_single_frame
                    && timer_change.is_none()
                    && retained_last.is_none()
                    && changed <= first
                    && last < committed_end
                    && self.frame_covers(first, last)
                    && index.checked_add(1) == Some(self.cells.len())
                    && self.cell_heights.only_dirty_cell(index, self.cells.len())
                    && self.cells.get(index).is_some_and(|cell| {
                        matches!(cell.cell(), ChatCell::AssistantMessage(_)) && cell.is_streaming()
                    });
                if !single_frame {
                    return None;
                }
            }
        }
        Some(SelectionFrameCheck {
            area,
            first,
            last,
            header,
            committed_end,
            pending_row,
            stable_until,
            single_frame,
        })
    }

    fn frame_covers(&self, first: usize, last: usize) -> bool {
        let start = self.geometry.scroll_offset;
        first >= start && last.saturating_sub(start) < usize::from(self.geometry.area.height)
    }

    pub(crate) fn finish_selection_frame(&mut self, check: SelectionFrameCheck) -> bool {
        let committed_end = self.header_lines.len() + self.cell_heights.total();
        let pending_end = self.stable_pending_end(committed_end);
        let valid = self.geometry.area == check.area
            && check.header == self.header_lines.len()
            && check.last < self.last_total.max(1)
            && (!check.single_frame
                || (check.last < committed_end && self.frame_covers(check.first, check.last)))
            && check.pending_row.is_none_or(|row| {
                committed_end == check.committed_end && row < pending_end - committed_end
            });
        if valid && let Some(retained) = &mut self.retained_selection {
            retained.stable_until = check.stable_until.min(pending_end);
        }
        valid
    }

    fn stable_pending_end(&self, committed_end: usize) -> usize {
        committed_end
            + self
                .pending_frame
                .matching_rows(&self.pending, &self.pending_heights)
    }

    pub(crate) fn record_selection_frame(&mut self, selection_end: Option<usize>) {
        if let Some(selection) = &mut self.retained_selection {
            selection.drawn_end = selection_end;
        }
        if self.geometry.area.is_empty() {
            self.pending_frame = PendingFrame::default();
            return;
        }
        self.drawn_header_height = self.header_lines.len();
        let committed_end = self.drawn_header_height + self.cell_heights.total();
        let visible_end = self.geometry.scroll_offset + usize::from(self.geometry.area.height) - 1;
        let last = selection_end
            .into_iter()
            .chain(
                self.retained_selection
                    .as_ref()
                    .and_then(RetainedSelection::last_row),
            )
            .fold(visible_end, usize::max);
        let Some(row) = last
            .min(self.last_total.saturating_sub(1))
            .checked_sub(committed_end)
        else {
            self.pending_frame = PendingFrame::default();
            return;
        };
        if row
            >= self
                .pending_frame
                .matching_rows(&self.pending, &self.pending_heights)
        {
            self.pending_frame = PendingFrame::capture(&self.pending, &self.pending_heights, row);
        }
    }

    #[cfg(test)]
    pub(crate) fn retained_selection_usage(&self) -> (usize, usize) {
        self.retained_selection
            .as_ref()
            .map_or((0, 0), RetainedSelection::usage)
    }

    #[cfg(test)]
    pub(crate) fn set_selection_budget(&mut self, rows: usize, bytes: usize) {
        self.retained_selection
            .as_mut()
            .unwrap()
            .set_budget(rows, bytes);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::text::Line;

    use super::super::ChatCell;
    // 用户气泡的左边距（`super::super::media::LEFT_INSET`）：夹具拿它跟记账比对。
    use super::super::media::LEFT_INSET as USER_MESSAGE_INSET;

    use crate::ui::selection::Selection;
    use crate::ui::selection::SelectionPoint;

    use super::super::Submission;
    use super::super::test_support::{
        buffer_text, render_view, render_view_in, reversed_columns, selection_over,
    };

    #[test]
    fn test_geometry_records_the_frame_that_was_rendered() {
        let mut view = ChatView::new();
        // 30 lines of content in a 12-row band: auto-scroll pins the frame to
        // the bottom, so the geometry must carry the *pinned* offset.
        let text = (0..30)
            .map(|i| format!("row-{i}"))
            .collect::<Vec<_>>()
            .join("\n");
        view.push(ChatCell::UserMessage(text.into()));
        let band = Rect::new(0, 1, 40, 12);
        let _ = render_view_in(&mut view, Rect::new(0, 0, 40, 20), band);
        let geom = view.geometry();
        assert_eq!(geom.area, band);
        assert_eq!(geom.scroll_offset, view.scroll_position());
        assert_eq!(geom.scroll_offset, view.content_height() - 12);
    }

    #[test]
    fn test_content_point_maps_screen_rows_and_clamps() {
        let mut view = ChatView::new();
        view.push(ChatCell::UserMessage("hello".into()));
        let band = Rect::new(2, 1, 30, 10);
        let _ = render_view_in(&mut view, Rect::new(0, 0, 40, 20), band);

        // Inside the band: content row = scroll + (row - band.top), clamped
        // into the content — this conversation is only three rows tall, so a
        // row further down the band maps to its last row.
        let point = view.content_point_at(7, 4).expect("inside the band");
        assert_eq!((point.row, point.col), (2, 5));
        assert!(view.contains_screen(7, 4));

        // Pointer outside the band clamps to the nearest edge instead of failing — edge drags (and their auto-scroll)
        // depend on this. The row clamps twice: into the band, then into the content (the blank rows below a short
        // conversation are not content).
        assert_eq!(view.content_point_at(0, 0).map(|p| p.row), Some(0));
        assert_eq!(view.content_point_at(0, 0).map(|p| p.col), Some(0));
        assert_eq!(view.content_point_at(99, 99).map(|p| p.row), Some(2));
        assert_eq!(view.content_point_at(99, 99).map(|p| p.col), Some(29));
        assert!(!view.contains_screen(1, 4), "left of the band");
        assert!(!view.contains_screen(7, 11), "below the band");

        // Reverse mapping agrees.
        assert_eq!(view.screen_row_of(3), Some(4));
        assert_eq!(view.screen_row_of(9), Some(10));
        assert_eq!(view.screen_row_of(10), None, "scrolled out of the band");
    }

    #[test]
    fn test_mapping_follows_a_scrolled_frame() {
        let mut view = ChatView::new();
        let text = (0..30)
            .map(|i| format!("row-{i}"))
            .collect::<Vec<_>>()
            .join("\n");
        view.push(ChatCell::UserMessage(text.into()));
        let band = Rect::new(0, 0, 40, 10);
        let _ = render_view_in(&mut view, Rect::new(0, 0, 40, 10), band);

        // Pinned to the bottom: the first visible row is not content row 0.
        let first = view.geometry().scroll_offset;
        assert_eq!(view.screen_row_of(0), None);
        assert_eq!(view.content_point_at(0, 0).map(|p| p.row), Some(first));
        assert_eq!(view.screen_row_of(first), Some(0));

        // Scroll up five rows: the mapping follows the new frame, so the same
        // screen row now points at different content.
        view.scroll_up(5);
        let _ = render_view_in(&mut view, Rect::new(0, 0, 40, 10), band);
        assert_eq!(view.geometry().scroll_offset, first - 5);
        assert_eq!(view.content_point_at(0, 0).map(|p| p.row), Some(first - 5));
    }

    /// 一条带图的用户消息把标签行画在正文之后（frame 断言）：历史行与 pending 行
    /// 用的是同一段文本（提交不重拼），形状 = composer chip 的记法。
    #[test]
    fn picture_labels_reach_the_frame_for_pending_and_history() {
        let picture = crate::util::image_compress::CompressedImage {
            bytes: vec![0xFF; 393_216],
            width: 1024,
            height: 768,
        };
        let mut view = ChatView::new();
        view.push_committed_user_message(
            None,
            Submission::new("看这张", vec![picture.clone()]).body(),
        );
        view.push_pending("req-2".into(), Submission::new("排队中", vec![picture]));

        let text = buffer_text(&render_view(&mut view, 40, 12));
        // CJK 字素在 buffer 里各占一格 + 一个填充空格，比较前把空格收掉。
        let tight = text.replace(' ', "");
        assert!(tight.contains("看这张"), "{text}");
        assert!(tight.contains("排队中"), "{text}");
        assert_eq!(
            text.matches("[Image #1 1024×768 384KB]").count(),
            2,
            "历史行与 pending 行各画一条：{text}"
        );
    }

    #[test]
    fn test_paint_selection_marks_only_the_selected_cells() {
        let mut view = ChatView::new();
        view.push(ChatCell::UserMessage("hello world".into()));
        let band = Rect::new(2, 3, 30, 8);
        let mut buf = render_view_in(&mut view, Rect::new(0, 0, 40, 20), band);
        let before = buf.clone();

        // Row 1 of the user cell is the text row ("hello world" at column 2).
        let bounds = (SelectionPoint::chat(1, 2), SelectionPoint::chat(1, 13));
        view.paint_selection(&mut buf, &selection_over(bounds));

        assert_eq!(
            reversed_columns(&buf, band.y + 1),
            (band.x + 2..band.x + 13).collect::<Vec<u16>>(),
            "exactly the selected span is highlighted"
        );
        for y in buf.area.y..buf.area.bottom() {
            for x in buf.area.x..buf.area.right() {
                if y == band.y + 1 && x >= band.x + 2 && x < band.x + 13 {
                    continue;
                }
                assert_eq!(
                    buf[(x, y)],
                    before[(x, y)],
                    "cell ({x},{y}) must be untouched"
                );
            }
        }
    }

    #[test]
    fn test_paint_selection_covers_both_cells_of_a_wide_grapheme() {
        let mut view = ChatView::new();
        view.push(ChatCell::UserMessage("你好世界".into()));
        let band = Rect::new(0, 0, 20, 6);
        let mut buf = render_view_in(&mut view, Rect::new(0, 0, 20, 6), band);

        // Text starts at column 2; "你好" occupies columns 2..6 (two 2-wide
        // graphemes). Selecting only the first cell of "好" must still paint
        // the whole character.
        let bounds = (SelectionPoint::chat(1, 2), SelectionPoint::chat(1, 5));
        view.paint_selection(&mut buf, &selection_over(bounds));
        assert_eq!(
            reversed_columns(&buf, 1),
            (2..6).collect::<Vec<u16>>(),
            "a partially selected wide grapheme is painted whole"
        );
        assert!(
            reversed_columns(&buf, 0).is_empty(),
            "the padding row stays clean"
        );
    }

    #[test]
    fn test_paint_selection_clips_to_the_band() {
        let mut view = ChatView::new();
        view.push(ChatCell::UserMessage("hello".into()));
        let band = Rect::new(5, 2, 10, 3);
        let mut buf = render_view_in(&mut view, Rect::new(0, 0, 20, 10), band);
        let before = buf.clone();

        // Greedy bounds covering the whole content — only the band may be
        // painted, and only up to the band's own columns.
        let bounds = (SelectionPoint::chat(0, 0), SelectionPoint::chat(0, 40));
        view.paint_selection(&mut buf, &selection_over(bounds));
        for y in buf.area.y..buf.area.bottom() {
            for x in buf.area.x..buf.area.right() {
                let inside_band =
                    x >= band.x && x < band.right() && y >= band.y && y < band.bottom();
                if inside_band && y == band.y {
                    continue;
                }
                assert_eq!(buf[(x, y)], before[(x, y)], "({x},{y}) is outside the band");
            }
        }
        assert_eq!(
            reversed_columns(&buf, band.y),
            (band.x..band.right()).collect::<Vec<u16>>()
        );
    }

    #[test]
    fn test_paint_selection_ignores_a_composer_selection() {
        let mut view = ChatView::new();
        view.push(ChatCell::UserMessage("hello".into()));
        let band = Rect::new(0, 0, 20, 6);
        let mut buf = render_view_in(&mut view, Rect::new(0, 0, 20, 6), band);
        let before = buf.clone();

        // A selection anchored in the other region has no chat bounds: the
        // two coordinate spaces never share a highlight.
        let mut selection = Selection::default();
        selection.begin(SelectionPoint::composer(0, 0));
        selection.drag_to(SelectionPoint::composer(0, 5));
        view.paint_selection(&mut buf, &selection);
        assert_eq!(buf, before, "a composer selection must not paint here");
    }

    #[test]
    fn test_capture_and_selected_text_from_the_rendered_frame() {
        let mut view = ChatView::new();
        view.push(ChatCell::UserMessage("hello world".into()));
        let band = Rect::new(0, 0, 30, 8);
        let buf = render_view_in(&mut view, Rect::new(0, 0, 30, 8), band);
        view.capture_visible_rows(&buf);

        let text = view.selected_text((SelectionPoint::chat(1, 2), SelectionPoint::chat(1, 13)));
        assert_eq!(text.as_deref(), Some("hello world"));
    }

    #[test]
    fn test_selected_text_keeps_cjk_free_of_phantom_spaces() {
        let mut view = ChatView::new();
        view.push(ChatCell::UserMessage("你好世界".into()));
        let band = Rect::new(0, 0, 30, 8);
        let buf = render_view_in(&mut view, Rect::new(0, 0, 30, 8), band);
        view.capture_visible_rows(&buf);

        // Columns 2..10 cover "你好世界" (four 2-wide graphemes).
        let text = view.selected_text((SelectionPoint::chat(1, 2), SelectionPoint::chat(1, 10)));
        assert_eq!(text.as_deref(), Some("你好世界"));
        assert!(
            !text.as_deref().unwrap().contains(' '),
            "no filler cell may leak a space inside the CJK run"
        );
    }

    #[test]
    fn test_selected_text_is_none_without_a_snapshot() {
        let mut view = ChatView::new();
        view.push(ChatCell::UserMessage("hello".into()));
        let _ = render_view_in(&mut view, Rect::new(0, 0, 30, 8), Rect::new(0, 0, 30, 8));
        // No capture (no drag in flight) → nothing to copy.
        assert_eq!(
            view.selected_text((SelectionPoint::chat(0, 0), SelectionPoint::chat(1, 5),)),
            None
        );
    }

    #[test]
    fn test_capture_clears_when_the_band_collapses() {
        let mut view = ChatView::new();
        view.push(ChatCell::UserMessage("hello".into()));
        let buf = render_view_in(&mut view, Rect::new(0, 0, 30, 8), Rect::new(0, 0, 30, 8));
        view.capture_visible_rows(&buf);
        assert!(!view.snapshot.is_empty());

        // A collapsed band (zero height) must drop the mapping *and* the
        // snapshot — a stale rect could otherwise accept presses.
        let _ = render_view_in(&mut view, Rect::new(0, 0, 30, 8), Rect::new(0, 0, 30, 0));
        assert_eq!(view.geometry().area, Rect::ZERO);
        assert!(view.content_point_at(1, 1).is_none());
        view.capture_visible_rows(&buf);
        assert!(view.snapshot.is_empty());
    }

    #[test]
    fn snapshot_capture_describes_the_frame_it_came_from() {
        let mut view = ChatView::new();
        let text = (0..30)
            .map(|i| format!("line-{i}"))
            .collect::<Vec<_>>()
            .join("\n");
        view.push(ChatCell::UserMessage(text.into()));
        let band = Rect::new(3, 2, 30, 8);
        let buf = render_view_in(&mut view, Rect::new(0, 0, 40, 20), band);
        view.capture_visible_rows(&buf);

        let snapshot = &view.snapshot;
        let offset = snapshot.scroll_offset;
        assert_eq!(offset, view.geometry().scroll_offset);
        assert_eq!(snapshot.width, band.width);
        assert_eq!(snapshot.rows.len(), band.height as usize);
        assert_eq!(
            offset, 24,
            "pinned to the bottom of 32 rows in an 8-row band"
        );
        assert_eq!(
            snapshot.row(offset).map(|row| row.inset),
            Some(USER_MESSAGE_INSET),
            "the user-message padding is recorded per row"
        );
        assert_eq!(
            snapshot.row(offset - 1),
            None,
            "row above the captured band"
        );
        assert_eq!(
            snapshot.row(offset + band.height as usize),
            None,
            "row below the captured band"
        );
    }

    #[test]
    fn snapshot_text_uses_its_own_frame_coordinates() {
        let mut view = ChatView::new();
        let text = (0..30)
            .map(|i| format!("row-{i:02}"))
            .collect::<Vec<_>>()
            .join("\n");
        view.push(ChatCell::UserMessage(text.into()));
        let band = Rect::new(0, 0, 40, 10);
        let buf = render_view_in(&mut view, band, band);
        view.capture_visible_rows(&buf);
        // Row 0 of a user message is its top padding, the text lines follow,
        // and the view is pinned to the bottom of the 32-row content.
        let offset = view.geometry().scroll_offset;
        assert_eq!(offset, 22);

        // The text starts after the 2-column padding inset.
        let bounds = (
            SelectionPoint::chat(offset, 2),
            SelectionPoint::chat(offset, 8),
        );
        assert_eq!(view.selected_text(bounds).as_deref(), Some("row-21"));

        // A later frame at a different offset moves the *geometry*, not the
        // snapshot: the copy still answers from the frame the snapshot
        // describes (an extraction through the new offset would read row-24).
        view.scroll_up(3);
        let _ = render_view_in(&mut view, band, band);
        assert_eq!(view.geometry().scroll_offset, offset - 3);
        assert_eq!(view.selected_text(bounds).as_deref(), Some("row-21"));
    }

    #[test]
    fn snapshot_rows_below_the_content_default_to_inset_zero() {
        // `frame_insets` only covers the rows this frame drew, so the blank
        // rows below a short conversation have no entry at all — they must fall
        // back to "no padding", not to the last cell's inset.
        let mut view = ChatView::new();
        view.push(ChatCell::UserMessage("hi".into()));
        let band = Rect::new(0, 0, 20, 6);
        let buf = render_view_in(&mut view, band, band);
        view.capture_visible_rows(&buf);
        let insets: Vec<u16> = view.snapshot.rows.iter().map(|row| row.inset).collect();
        assert_eq!(
            insets,
            vec![
                USER_MESSAGE_INSET,
                USER_MESSAGE_INSET,
                USER_MESSAGE_INSET,
                0,
                0,
                0
            ],
            "the three user-message rows are padded, the blank rows below are not"
        );
    }

    #[test]
    fn snapshot_is_empty_when_the_band_has_no_width() {
        // The degenerate band has two shapes — no height and no width. Both
        // must clear the mapping *and* the snapshot (a stale rect could accept
        // presses, a stale snapshot could copy invisible rows).
        let mut view = ChatView::new();
        view.push(ChatCell::UserMessage("hello".into()));
        let buf = render_view_in(&mut view, Rect::new(0, 0, 30, 8), Rect::new(0, 0, 0, 8));
        assert_eq!(view.geometry().area, Rect::ZERO);
        view.capture_visible_rows(&buf);
        assert!(view.snapshot.is_empty());
        assert_eq!(
            view.selected_text((SelectionPoint::chat(0, 0), SelectionPoint::chat(0, 5))),
            None
        );
    }

    #[test]
    fn snapshot_row_insets_match_the_rendered_rows() {
        // The inset table is recorded by the render walk itself (`ChatView::frame_insets` ← `ChatViewWidget::render`);
        // this compares it against the columns actually written into the buffer, so a row whose text starts somewhere
        // other than its recorded inset turns red here.
        let mut view = ChatView::new();
        view.set_header(vec![Line::from("wing header")]);
        view.push(ChatCell::UserMessage("first question".into()));
        view.push(ChatCell::AssistantMessage("answer".into()));
        view.push_pending("req-1".into(), Submission::text("queued"));
        let band = Rect::new(0, 0, 30, 14);
        let buf = render_view_in(&mut view, band, band);
        view.capture_visible_rows(&buf);

        let mut padded_rows = 0;
        let mut flush_rows = 0;
        for (index, row) in view.snapshot.rows.iter().enumerate() {
            let columns = buffer_row_graphemes(&buf, band.y + index as u16, band);
            let first_text = columns.iter().position(|g| !g.symbol.trim().is_empty());
            match (row.inset, first_text) {
                (0, Some(col)) => {
                    assert_eq!(col, 0, "row {index}: inset 0 must start at the band's edge");
                    flush_rows += 1;
                }
                // A blank row (padding / trailing blank line / below content).
                (_, None) => {}
                (inset, Some(col)) => {
                    assert_eq!(
                        col, inset as usize,
                        "row {index}: the recorded inset must be where the text starts"
                    );
                    padded_rows += 1;
                }
            }
        }
        assert!(
            padded_rows > 0 && flush_rows > 0,
            "the fixture must cover both a padded and an unpadded row (padded={padded_rows}, flush={flush_rows})"
        );
    }

    #[test]
    fn empty_snapshot_yields_no_text_and_no_row() {
        let snapshot = FrameSnapshot::default();
        assert!(snapshot.is_empty());
        assert_eq!(snapshot.row(0), None);
        assert_eq!(
            snapshot.text((SelectionPoint::chat(0, 0), SelectionPoint::chat(0, 5))),
            None
        );
    }
}
