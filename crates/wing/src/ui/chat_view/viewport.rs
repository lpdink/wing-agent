//! The viewport: scroll position, the follow contract, the per-frame geometry and the widget that
//! draws the band.
//!
//! VIRTUALIZED drawing with a height cache: `update_heights` refreshes stale transcript heights
//! and checks the pending queue (through `CachedCell`), the widget walks the cells that intersect the visible window and
//! renders each one — pre-wrapped streaming lines are blitted directly, everything else goes through
//! `Paragraph`.
//!
//! This layer knows *how tall* and *where*, never *what* a cell means: the only cell-type branch is
//! the user-message row layout — full-width background plus the text inset — which is a layout fact
//! rather than a semantic decision, and no business field (tool call ids, session state, …) is ever
//! read here.
//!
//! The scroll position / usage read-out this viewport's state feeds lives in the composer's meta rail
//! (`ui::input_area::chrome`) — it is part of the input card's bottom border, not of the band.

use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::Style;
use ratatui::widgets::Paragraph;
use ratatui::widgets::Widget;
use ratatui::widgets::Wrap;

use crate::render::markdown::MAX_ANCHOR_ROWS;
use crate::render::renderable::CellContext;

use super::ChatCell;
use super::ChatView;
use super::FrameImage;
use super::image::frame_image_for;
use super::link::LinkTable;
use super::link::place_links;

/// Screen geometry of the last chat render.
///
/// Both fields describe *the frame that was actually drawn*: the chat band's
/// rect and the scroll offset that frame ended up using. Auto-scroll pins
/// `scroll_offset` to the bottom **during** the render, so the value read
/// before the frame is not the one the user saw — every content ↔ screen
/// mapping (selection, hit testing) must go through this struct instead of
/// re-deriving it from the "current" state.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ChatGeometry {
    /// The chat viewport (chat band) as laid out in the last frame.
    pub area: Rect,
    /// Scroll offset the last frame was rendered with.
    pub scroll_offset: usize,
}

impl ChatView {
    /// Whether auto-scroll is active (view is pinned to the bottom).
    ///
    /// The follow contract: pinned → new content scrolls into view; the user
    /// scrolling up clears the pin (reading history is never yanked back by
    /// streaming deltas); scrolling back to the bottom edge re-arms it. All
    /// scrolling entries (wheel, PageUp/PageDown, Ctrl+arrows, jumps) share
    /// this state, so the contract lives in the scroll methods below.
    ///
    /// A drag selection freezes the contract outright ([`Self::unfollow`]) —
    /// see `follow_frozen`.
    pub fn is_at_bottom(&self) -> bool {
        self.auto_scroll
    }

    /// Scroll up by N lines — leaves the follow state (reading history).
    pub fn scroll_up(&mut self, n: usize) {
        self.follow_frozen = false;
        self.auto_scroll = false;
        self.scroll_offset = self.scroll_offset.saturating_sub(n);
    }

    /// Scroll down by N lines within a `viewport_h`-tall viewport.
    ///
    /// The bottom edge is derived from `last_total` (content height
    /// recorded by the last render). Reaching it re-arms `auto_scroll`
    /// synchronously — without waiting for the next render pass — so every
    /// scrolling entry (wheel, PageDown, Ctrl+Down) re-arms the follow
    /// contract the moment the view hits the bottom, even while new content
    /// is streaming.
    pub fn scroll_down(&mut self, n: usize, viewport_h: usize) {
        self.follow_frozen = false;
        let max_scroll = self.last_total.saturating_sub(viewport_h);
        if self.scroll_offset >= max_scroll {
            self.auto_scroll = true;
            return;
        }
        self.scroll_offset = (self.scroll_offset + n).min(max_scroll);
        if self.scroll_offset >= max_scroll {
            self.auto_scroll = true;
        }
    }

    /// Scroll by one page up (leaves the follow state).
    pub fn page_up(&mut self, page_height: usize) {
        self.scroll_up(page_height);
    }

    /// Scroll by one page down (re-arms the follow state at the bottom edge).
    pub fn page_down(&mut self, page_height: usize, viewport_h: usize) {
        self.scroll_down(page_height, viewport_h);
    }

    /// Jump to top (leaves the follow state).
    pub fn jump_top(&mut self) {
        self.follow_frozen = false;
        self.auto_scroll = false;
        self.scroll_offset = 0;
    }

    /// Jump to bottom (re-arms the follow state).
    pub fn jump_bottom(&mut self) {
        self.follow_frozen = false;
        self.auto_scroll = true;
    }

    /// Freeze the follow contract without moving the viewport.
    ///
    /// Used while a text selection is in progress: the render pins the
    /// viewport to the bottom edge and re-arms `auto_scroll` whenever the
    /// offset sits there, so clearing the flag alone would be undone by the
    /// very next frame — exactly the "drag on the newest output" case. While
    /// frozen, only a scroll entry ([`Self::scroll_up`] / [`Self::scroll_down`]
    /// / [`Self::jump_top`] / [`Self::jump_bottom`]) may lift it: the release path calls
    /// `scroll_down(0, viewport_h)`, which judges the bottom edge without
    /// moving and re-arms follow when the view is still there.
    pub fn unfollow(&mut self) {
        self.auto_scroll = false;
        self.follow_frozen = true;
    }

    /// Whether the follow state is frozen by an in-flight drag.
    pub fn is_follow_frozen(&self) -> bool {
        self.follow_frozen
    }

    /// Geometry of the last render — see [`ChatGeometry`].
    pub fn geometry(&self) -> ChatGeometry {
        self.geometry
    }

    /// Set an absolute scroll offset in lines — the scrollbar's track click
    /// and thumb drag.
    ///
    /// The follow contract applies to this entry as well: any offset above the
    /// bottom edge leaves the follow state (the user chose where to read),
    /// and reaching the bottom edge re-arms it (dragging the bar all the way
    /// down behaves like rolling the wheel to the end). The bottom edge comes
    /// from `last_total`, so the judgement does not wait for the next render.
    /// Like every other scroll entry it lifts the drag freeze, see
    /// [`Self::unfollow`].
    pub fn scroll_to(&mut self, offset: usize, viewport_h: usize) {
        self.follow_frozen = false;
        let max_scroll = self.last_total.saturating_sub(viewport_h);
        self.scroll_offset = offset.min(max_scroll);
        self.auto_scroll = self.scroll_offset >= max_scroll;
    }

    /// Total content height from the last render (header + cells).
    /// `0` before the first render.
    pub fn content_height(&self) -> usize {
        self.last_total
    }

    /// Current scroll offset in lines.
    pub fn scroll_position(&self) -> usize {
        self.scroll_offset
    }

    /// 第 `index` 格在内容坐标里的顶部行号（header 之下，0 基）。
    ///
    /// 用的是**最近一帧**量到的高度：`CellHeights::refresh` 每帧覆盖到
    /// `cells.len()`，所以渲染过一帧之后 `start(i)` 就是那一帧的真实行号（宽度变了
    /// 下一帧自动重算）。两道守卫把「还没量过」挡成 `None`：首帧之前（高度表空）、
    /// 或刚追加 / 换过还没渲染的格 —— 调用方不猜坐标。
    pub fn cell_top_line(&self, index: usize) -> Option<usize> {
        if index >= self.cells.len() || index >= self.cell_heights.len() {
            return None;
        }
        Some(self.header_height() + self.cell_heights.start(index))
    }

    /// 下一帧的绝对截止时刻 —— `None` = 没有活跃块 / 块不在视口里，帧驱动
    /// 就此 park（看不见的动画不花钱，同欢迎屏的 `next_frame`）。
    ///
    /// 归在视口层：**内容模型不读几何**（见 `model.rs` 的文件头约定），
    /// 「块在不在屏幕上」只有这一层回答得了。
    pub fn reasoning_sweep_deadline(&self, now: std::time::Instant) -> Option<std::time::Instant> {
        let index = self.last_active_thinking()?;
        if !self.cell_in_view(index) {
            return None;
        }
        let block = match self.cells.get(index)?.cell() {
            ChatCell::Thinking(block) => block,
            _ => return None,
        };
        block.next_frame(now, crate::ui::cells::thinking::SWEEP_FRAME_STEP)
    }

    /// 第 `index` 个 cell 的虚拟行区间与当前视口相交吗。
    ///
    /// 用最近一帧的几何（`scroll_offset` / 视口高度）与高度表：动画门控要
    /// 在**不渲染**的情况下回答"它在屏幕上吗"。
    fn cell_in_view(&self, index: usize) -> bool {
        let viewport = self.geometry.area.height as usize;
        if viewport == 0 {
            return false;
        }
        if index >= self.cell_heights.len() {
            return false;
        }
        let header = self.header_lines.len();
        let start = header + self.cell_heights.start(index);
        let end = header + self.cell_heights.end(index);
        let top = self.geometry.scroll_offset;
        start < top + viewport && end > top
    }

    fn update_heights(&mut self, width: u16, ctx: &CellContext<'_>) {
        self.cell_heights
            .refresh(&mut self.cells, width, ctx, |cell| {
                let epoch = cell.candidates_epoch();
                let height = cell.compute_height(width, ctx);
                self.candidates_dirty |= epoch != cell.candidates_epoch();
                height
            });
        self.pending_heights.resize(self.pending.len(), 0);
        for (i, msg) in self.pending.iter_mut().enumerate() {
            self.pending_heights[i] = msg.cell.compute_height(width, ctx);
        }
    }
}

/// Widget for rendering the chat viewport (content only — the overlay
/// scrollbar is painted separately by `App::draw`).
pub struct ChatViewWidget<'a> {
    view: &'a mut ChatView,
    ctx: CellContext<'a>,
}

impl<'a> ChatViewWidget<'a> {
    pub fn new(view: &'a mut ChatView, ctx: CellContext<'a>) -> Self {
        Self { view, ctx }
    }
}

impl Widget for ChatViewWidget<'_> {
    fn render(self, area: Rect, buf: &mut Buffer) {
        if area.height == 0 || area.width == 0 {
            // A collapsed band cannot be selected — clear the mapping so the
            // app's hit test rejects every press instead of using a stale rect.
            self.view.geometry = ChatGeometry::default();
            self.view.frame_links = LinkTable::new();
            self.view.frame_images = Vec::new();
            self.view.frame_insets = Vec::new();
            return;
        }

        // The whole area is the chat viewport (header + cells only — the
        // composer lives in a fixed layout block owned by the App).
        let content_area = area;
        let visible = area.height as usize;

        // Update heights for stale cells.
        self.view.update_heights(area.width, &self.ctx);
        let header_height = self.view.header_lines.len();
        let cell_total: usize = self.view.cell_heights.total();
        let pending_total: usize = self.view.pending_heights.iter().sum();
        let total = header_height + cell_total + pending_total;

        // Record the content height so `scroll_down` can detect the bottom
        // edge and re-arm auto-scroll between renders.
        self.view.last_total = total;

        // Auto-scroll: pin to bottom.
        if self.view.auto_scroll {
            self.view.scroll_offset = total.saturating_sub(visible);
        }

        // Clamp scroll offset.
        let max_scroll = total.saturating_sub(visible);
        if self.view.scroll_offset > max_scroll {
            self.view.scroll_offset = max_scroll;
        }

        // Re-enable auto_scroll if scrolled to bottom — unless a drag has the
        // contract frozen (`unfollow`): "at the bottom" is exactly where such
        // a drag starts, and re-arming here would let the next streaming delta
        // yank the view (and the highlighted rows) away.
        if !self.view.follow_frozen && self.view.scroll_offset >= max_scroll && total > 0 {
            self.view.auto_scroll = true;
        }

        let scroll = self.view.scroll_offset;

        // Record the geometry this frame was rendered with. The selection
        // maps content rows ↔ screen rows through it, so it must be the value
        // the frame *ended up* using — auto-scroll pinning and the clamp
        // above may have moved it after the frame started.
        self.view.geometry = ChatGeometry {
            area,
            scroll_offset: scroll,
        };

        // Links of this frame: screen row -> intervals (absolute columns).
        // Collected while the cells render and installed at the end, so a
        // half-rendered frame can never be hit-tested.
        let mut frame_links = LinkTable::new();

        // Pictures of this frame: one paint request per visible anchor, in
        // anchor order. Also installed at the end (`frame_images`), and painted
        // by the app *after* every overlay — see `ui::chat_view::image`.
        let mut frame_images: Vec<FrameImage> = Vec::new();

        // Left padding (columns) of every drawn band row, in row order — the
        // copy path skips it (`frame_insets`). Recorded by the very walk that
        // draws the row, like the link and picture tables, so the layout has a
        // single implementation: a row's padding is what its drawer says it is.
        let mut frame_insets: Vec<u16> = Vec::with_capacity(visible);

        // Virtualized rendering: header + cells.
        let view_end = scroll + visible;

        // Track current y position in the content area.
        let mut render_y: u16 = content_area.y;

        // Render header lines (scroll-aware).
        if header_height > 0 {
            let cell_start = 0usize;
            let cell_end = header_height;

            if cell_end > scroll && cell_start < view_end {
                let skip = scroll.saturating_sub(cell_start);
                let cell_visible = cell_end.min(view_end) - cell_start.max(scroll);
                let header_area = Rect::new(
                    content_area.x,
                    render_y,
                    content_area.width,
                    cell_visible as u16,
                );
                Paragraph::new(self.view.header_lines.clone())
                    .scroll((skip as u16, 0))
                    .render(header_area, buf);
                frame_insets.resize(frame_insets.len() + cell_visible, 0);
                render_y += cell_visible as u16;
            }
        }

        // Render cells + pending messages in one virtual coordinate space
        // (accumulated starts after header). Pending messages extend the
        // space below all committed cells, so auto-scroll keeps the user's
        // queued submissions in view while the turn streams on above them.
        //
        // Every row this walk draws also appends its left padding to
        // `frame_insets`; the copy path reads that table instead of replaying
        // the layout (the test `frame::tests::snapshot_row_insets_match_the_rendered_rows`
        // compares the table against the columns actually written).
        let cell_count = self.view.cell_heights.len();
        let pending_count = self.view.pending_heights.len();
        let first = self
            .view
            .cell_heights
            .first_visible(scroll.saturating_sub(header_height));
        let mut accumulated = header_height + self.view.cell_heights.start(first);

        for i in first..cell_count + pending_count {
            let cell_start = accumulated;
            let cell_end = if i < cell_count {
                header_height + self.view.cell_heights.end(i)
            } else {
                accumulated + self.view.pending_heights[i - cell_count]
            };
            accumulated = cell_end;

            // Skip cells entirely before the visible window.
            if cell_end <= scroll {
                continue;
            }
            // Stop once we've passed the visible window.
            if cell_start >= view_end {
                break;
            }

            // Calculate how much of this cell to skip (scroll into it).
            let skip = scroll.saturating_sub(cell_start);
            // Calculate visible height of this cell.
            let cell_visible = cell_end.min(view_end) - cell_start.max(scroll);

            if cell_visible == 0 {
                continue;
            }

            // This cell is visible — use cached lines and render directly.
            let cached = if i < cell_count {
                &mut self.view.cells[i]
            } else {
                &mut self.view.pending[i - cell_count].cell
            };
            let cell_area = Rect::new(
                content_area.x,
                render_y,
                content_area.width,
                cell_visible as u16,
            );

            // User-message bubbles inset their text (2 left, 1 top, 1 bottom) and scroll it
            // one row ahead of the cell (line 0 lives under the top padding). A picture's
            // screen row must be derived from **the same two numbers the Paragraph below
            // uses** — `cell_area.y + top_pad` and `skip - 1` — or a scrolled bubble places
            // its picture one row above the caption and the paint pass refuses it (the box
            // stays empty).
            let user_pads = cached.cell().is_user_bubble().then(|| {
                // Padding rows only consume visible height while actually on screen:
                // once the cell top is scrolled past (skip > 0) the top padding is gone,
                // and the bottom padding only exists when the cell end lies inside the
                // window. Reserving both unconditionally clipped the last text row
                // whenever the cell top was scrolled off (big-paste / replay bug).
                (usize::from(skip == 0), usize::from(cell_end <= view_end))
            });
            let (img_render_y, img_skip, img_visible) = match user_pads {
                Some((top, bottom)) => (
                    render_y + top as u16,
                    // `Paragraph::scroll(skip - 1)` below (`row 0 is top padding`).
                    skip.saturating_sub(1),
                    cell_visible.saturating_sub(top + bottom),
                ),
                None => (render_y, skip, cell_visible),
            };

            // A user bubble fills its whole box with the surface colour and
            // starts its text `LEFT_INSET` columns in; every other cell draws
            // from the band's edge.
            frame_insets.resize(
                frame_insets.len() + cell_visible,
                if user_pads.is_some() {
                    super::media::LEFT_INSET
                } else {
                    0
                },
            );

            // Pre-wrapped cells (streaming Thinking / AssistantMessage,
            // before and after their turn-end reconcile): every line is
            // already ≤ width — blit the visible slice directly, no
            // Paragraph wrap Composer, no to_vec clone.
            let epoch = cached.candidates_epoch();
            let prewrapped = cached.is_prewrapped(content_area.width, &self.ctx);
            let cell = cached.compute_cell_frame(content_area.width, &self.ctx);
            self.view.candidates_dirty |= i < cell_count && epoch != cell.candidates_epoch;
            if prewrapped {
                record_frame_images(
                    &mut frame_images,
                    &cell,
                    content_area,
                    skip,
                    render_y,
                    cell_visible,
                );
                let lines = cell.lines;
                let skip_lines = skip.min(lines.len());
                let end = (skip_lines + cell_visible).min(lines.len());
                for (row_in_cell, line) in lines[skip_lines..end].iter().enumerate() {
                    let row = Rect::new(
                        content_area.x,
                        render_y + row_in_cell as u16,
                        content_area.width,
                        1,
                    );
                    line.render(row, buf);
                }
                if cell.rows_exact {
                    place_links(
                        &mut frame_links,
                        buf,
                        cell.links,
                        content_area,
                        skip_lines,
                        render_y,
                        cell_visible,
                    );
                }
                render_y += cell_visible as u16;
                if render_y >= content_area.bottom() {
                    break;
                }
                continue;
            }

            record_frame_images(
                &mut frame_images,
                &cell,
                content_area,
                img_skip,
                img_render_y,
                img_visible,
            );

            // User messages (normal / pending / discarded): fill full-width
            // background before text rendering.
            // Line.style(bg) only covers text width (ratatui Paragraph limitation),
            // so we pre-fill the cell area with the background color.
            // Text is rendered in an inset area for padding (2 left, 1 top, 1 bottom).
            //
            // The inset is `media::LEFT_INSET` (one declaration shared with `frame`'s copy
            // table and `cached_cell`'s wrap width).
            if let Some((top_pad, bottom_pad)) = user_pads {
                let bg = Style::default().bg(self.ctx.palette.surface);
                for y in cell_area.y..cell_area.y + cell_area.height {
                    for x in cell_area.x..cell_area.x + cell_area.width {
                        buf[(x, y)].set_style(bg);
                    }
                }
                // Inset text area: 2 left, 1 top, 1 bottom padding.
                let text_area = Rect::new(
                    cell_area.x + super::media::LEFT_INSET,
                    cell_area.y + top_pad as u16,
                    cell_area.width.saturating_sub(super::media::TEXT_WIDTH_SUB),
                    cell_visible.saturating_sub(top_pad + bottom_pad) as u16,
                );
                // Row 0 is top padding.
                let (lines, scroll) =
                    cell.paragraph_window(skip.saturating_sub(1) as u16, text_area.height);
                Paragraph::new(lines.to_vec())
                    .wrap(Wrap { trim: false })
                    .scroll((scroll, 0))
                    .render(text_area, buf);
                render_y += cell_visible as u16;
                if render_y >= content_area.bottom() {
                    break;
                }
                continue;
            }

            let (lines, scroll) = cell.paragraph_window(skip as u16, cell_area.height);
            Paragraph::new(lines.to_vec())
                .wrap(Wrap { trim: false })
                .scroll((scroll, 0))
                .render(cell_area, buf);

            // The user-message branch above owns its own padding rows, so link
            // placement is confined to the plain cells (which is where markdown
            // links can appear anyway).
            if cell.rows_exact {
                place_links(
                    &mut frame_links,
                    buf,
                    cell.links,
                    content_area,
                    skip,
                    render_y,
                    cell_visible,
                );
            }

            render_y += cell_visible as u16;
            if render_y >= content_area.bottom() {
                break;
            }
        }

        // Install this frame's links (the hit test reads them between frames).
        self.view.frame_links = frame_links;
        // …and its pictures, in one assignment too: the app's paint pass reads
        // them right after this render (`frame_images`), and a frame that did
        // not lay one out must not leave a stale request behind.
        self.view.frame_images = frame_images;
        // …and the row paddings, same contract: the copy must skip the inset of
        // the rows *this* frame drew, not of a frame the user is not looking at.
        self.view.frame_insets = frame_insets;
    }
}

/// Record the picture requests of one cell's visible anchors.
///
/// Deliberately **not** gated on the cell-level `rows_exact`: that flag is the
/// *link* layer's precondition (its spans are turned into absolute columns and
/// rows for hit tests and OSC8 injection), while a picture only needs the rows
/// above it — the wrapped-row index gives the anchor's true screen row, so an
/// over-wide line elsewhere in the cell no longer suppresses the picture. What
/// remains is the visibility test: an anchor is recorded when its box meets the
/// cell's visible window (the app's paint pass re-checks the box's top-left cell
/// against the caption before covering it — see `app::images`).
fn record_frame_images(
    out: &mut Vec<FrameImage>,
    cell: &crate::ui::cached_cell::CellFrame<'_>,
    band: Rect,
    skip: usize,
    render_y: u16,
    cell_visible: usize,
) {
    // An anchor can start above the viewport and still intersect it. The layout caps each
    // image's height, so rows any further up cannot contribute to this frame.
    debug_assert!(
        cell.images
            .iter()
            .flatten()
            .all(|span| span.rows <= MAX_ANCHOR_ROWS)
    );
    let first = skip.saturating_sub(usize::from(MAX_ANCHOR_ROWS) - 1);
    let end = skip + cell_visible;
    if cell.image_rows.is_empty() {
        let rows = &cell.images[first.min(cell.images.len())..end.min(cell.images.len())];
        for span in rows.iter().flatten() {
            if let Some(frame) =
                frame_image_for(span, span.line, band, skip, render_y, cell_visible)
            {
                out.push(frame);
            }
        }
    } else {
        let first_anchor = cell.image_rows.partition_point(|&(_, row)| row < first);
        for &(line, row) in &cell.image_rows[first_anchor..] {
            if row >= end {
                break;
            }
            for span in &cell.images[line] {
                if let Some(frame) = frame_image_for(span, row, band, skip, render_y, cell_visible)
                {
                    out.push(frame);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::test_support::{
        buffer_text, make_ctx, render_view, render_view_in, test_ctx,
    };
    use super::*;
    use ratatui::text::Line;

    /// 快路的**前提**：一批「每行都装得下」的行，逐行 `Line::render` 与
    /// `Paragraph`（wrap + scroll）画出的缓冲区逐格相同 —— 对每一个滚动偏移都成立。
    ///
    /// 语料刻意带上各处分叉面：CJK（宽字素的隐藏格）、空行、多 span 样式、恰好等于宽度的
    /// 行、带底色的尾随空白。
    #[test]
    fn a_fitting_line_set_blits_identically_to_a_paragraph() {
        use ratatui::style::Color;
        use ratatui::style::Style;
        use ratatui::text::Span;

        let lines: Vec<Line<'static>> = vec![
            Line::from("第一行 CJK 文本两列"),
            Line::from(""),
            Line::from(vec![
                Span::styled("styled", Style::default().fg(Color::Red)),
                Span::raw(" plain tail"),
            ]),
            // 恰好等于区域宽度：`Paragraph` 在等号处不多折一行（快路的前提）。
            Line::from("x".repeat(24)),
            // 行尾空白带上底色才在缓冲区里可见：两种画法对「尾随空格保不保留」
            // 若有分歧，这里会红（无样式时空格与未写逐字节相同，看不见）。
            Line::from(vec![Span::styled(
                "trailing   ",
                Style::default().bg(Color::Blue),
            )]),
            Line::from("中文混排 english 混排"),
            Line::from(""),
            Line::from("tail with emoji 👍"),
        ];
        let area = Rect::new(0, 0, 24, 3);
        for skip in 0..=lines.len() + 1 {
            let mut paragraph = Buffer::empty(area);
            Paragraph::new(lines.clone())
                .wrap(Wrap { trim: false })
                .scroll((skip as u16, 0))
                .render(area, &mut paragraph);

            let mut blitted = Buffer::empty(area);
            let skip_lines = skip.min(lines.len());
            let end = (skip_lines + area.height as usize).min(lines.len());
            for (row, line) in lines[skip_lines..end].iter().enumerate() {
                line.render(
                    Rect::new(area.x, area.y + row as u16, area.width, 1),
                    &mut blitted,
                );
            }
            assert_eq!(blitted, paragraph, "skip = {skip}");
        }
    }

    #[test]
    fn the_tallest_image_is_recorded_until_its_last_row_leaves() {
        use crate::render::markdown::ImageSpan;
        use crate::render::picture::PictureSource;
        use crate::ui::cached_cell::CellFrame;

        let mut images = vec![Vec::new(); usize::from(MAX_ANCHOR_ROWS) + 1];
        images[0].push(ImageSpan {
            line: 0,
            column: 0,
            cols: 20,
            rows: MAX_ANCHOR_ROWS,
            source: PictureSource::File("/ws/tall.png".into()),
            alt: "tall picture".into(),
            px_w: 20,
            px_h: 720,
        });
        let cell = CellFrame {
            lines: &[],
            links: &[],
            images: &images,
            rows_exact: true,
            image_rows: &[],
            candidates_epoch: 0,
            wrapped_ends: &[],
        };
        let band = Rect::new(0, 0, 20, 1);
        let mut frames = Vec::new();
        record_frame_images(
            &mut frames,
            &cell,
            band,
            usize::from(MAX_ANCHOR_ROWS - 1),
            0,
            1,
        );
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].area, band);
        frames.clear();
        record_frame_images(&mut frames, &cell, band, usize::from(MAX_ANCHOR_ROWS), 0, 1);
        assert!(frames.is_empty());
    }

    #[test]
    fn paragraph_window_matches_full_reflow_at_every_scroll_offset() {
        let (palette, layout) = test_ctx();
        let ctx = make_ctx(&palette, &layout);
        let text = format!(
            "short\n\n{}\n{}\n{}\n{}\nend",
            "ｶﾞ".repeat(24),
            "لا".repeat(24),
            "⚠️ 中文 plain words ".repeat(40),
            "a".repeat(110)
        );
        let mut cell = crate::ui::cached_cell::CachedCell::new(ChatCell::UserMessage(text.into()));
        let width = 27;
        let height = cell.compute_height(width, &ctx);
        let frame = cell.compute_cell_frame(width, &ctx);
        let area = Rect::new(0, 0, width - super::super::media::TEXT_WIDTH_SUB, 4);
        for skip in 0..=height as u16 {
            let mut background = ratatui::buffer::Cell::EMPTY;
            background.set_style(Style::default().bg(palette.surface));
            let base = Buffer::filled(area, background);
            let mut full = base.clone();
            Paragraph::new(frame.lines.to_vec())
                .wrap(Wrap { trim: false })
                .scroll((skip, 0))
                .render(area, &mut full);
            let mut visible = base;
            let (lines, scroll) = frame.paragraph_window(skip, area.height);
            Paragraph::new(lines.to_vec())
                .wrap(Wrap { trim: false })
                .scroll((scroll, 0))
                .render(area, &mut visible);
            assert_eq!(visible, full, "scroll offset {skip}");
        }
    }

    #[test]
    fn offscreen_tool_results_update_the_height_index() {
        let mut view = ChatView::new();
        for id in ["tool-a", "tool-b"] {
            let tool = crate::ui::cells::tool_call::ToolCallBlock::new(
                "Bash".into(),
                serde_json::json!({"command": "pwd"}),
                id.into(),
            );
            view.push(ChatCell::ToolCall(tool));
        }
        view.set_tool_result_by_index(1, "first\nsecond".into(), true);
        view.push(ChatCell::UserMessage("visible tail".into()));
        let before = render_view(&mut view, 40, 3);
        let before_height = view.content_height();
        let before_offset = view.scroll_position();
        assert!(buffer_text(&before).contains("visible tail"));

        view.set_tool_result_by_index(0, "first\nsecond\nthird".into(), true);
        view.set_tool_result_by_index(1, "shorter".into(), true);
        let after = render_view(&mut view, 40, 3);
        assert_eq!(after, before);
        assert_eq!(view.content_height(), before_height + 2);
        assert_eq!(view.scroll_position(), before_offset + 2);

        view.jump_top();
        let at_top = render_view(&mut view, 40, 5);
        assert!(buffer_text(&at_top).contains("third"));
    }

    /// 帧级等价：同一段文本，「流式 cell 走到 finalize」与「普通冻结 cell」画出的整帧逐
    /// cell 相同 —— 包括把内容滚到中段（快路的 `skip` 映射只在滚动时才被走到）与本应
    /// 折行的行（长段落）。
    ///
    /// 本条锚定的是「两条快路之间」的等价（两边都断言走了 blit）；「快路 == `Paragraph`」
    /// 由上面的 `a_fitting_line_set_blits_identically_to_a_paragraph` 闭合。
    #[test]
    fn a_finalized_stream_and_a_plain_cell_render_the_same_frame() {
        let text = concat!(
            "第一段：这是一条足够长的中文正文，用来在 40 列下折成好几行，",
            "并让整段内容高过一块 8 行的视口。\n\n",
            "Second paragraph with plain ASCII prose that also wraps at this width, ",
            "long enough to push the total height past the band.\n\n",
            "- 列表项一\n",
            "- 列表项 two\n\n",
            "最后一段：末尾。"
        );
        let cut = text.find("Second").expect("fixture marker");
        let mut streaming = ChatView::new();
        streaming.append_to_last_assistant(&text[..cut]);
        streaming.append_to_last_assistant(&text[cut..]);
        streaming.finalize_streams();
        let mut plain = ChatView::new();
        plain.push(ChatCell::AssistantMessage(text.to_string()));
        let (palette, layout) = test_ctx();
        let ctx = make_ctx(&palette, &layout);
        // Pinned to the bottom of a band that cannot hold the whole message.
        assert_eq!(
            render_view(&mut streaming, 40, 8),
            render_view(&mut plain, 40, 8),
            "the finalized stream and the plain cell must draw the same frame"
        );
        // 两边都真的走了 blit 快路 —— 否则这条用例会退化成「Paragraph 对 Paragraph」。
        assert!(
            streaming.cells[0].is_prewrapped(40, &ctx),
            "the finalized stream blits"
        );
        assert!(
            plain.cells[0].is_prewrapped(40, &ctx),
            "a frozen cell whose lines all fit blits too"
        );
        // …and scrolled into the middle (the fast path's skip mapping).
        streaming.scroll_up(5);
        plain.scroll_up(5);
        assert_eq!(
            streaming.scroll_position(),
            plain.scroll_position(),
            "both views followed the same scroll entry"
        );
        assert_eq!(
            render_view(&mut streaming, 40, 8),
            render_view(&mut plain, 40, 8),
            "a scrolled frame must stay identical too"
        );
    }

    #[test]
    fn test_chat_view_scroll() {
        let mut view = ChatView::new();
        for i in 0..10 {
            view.push(ChatCell::UserMessage(format!("message {i}").into()));
        }
        assert!(view.auto_scroll);

        // Simulate the post-render state of a pinned view
        // (content height 100, viewport 20 → bottom edge at offset 80).
        view.last_total = 100;
        view.scroll_offset = 80;
        assert!(view.auto_scroll);

        // Up: leaves the bottom and disables auto-scroll.
        view.scroll_up(5);
        assert!(!view.auto_scroll);
        assert_eq!(view.scroll_offset, 75);

        // Down within the window: offset grows, still not at bottom.
        view.scroll_down(3, 20);
        assert_eq!(view.scroll_offset, 78);
        assert!(!view.auto_scroll);

        // Down reaching the bottom edge: clamped + auto-scroll re-armed.
        view.scroll_down(10, 20);
        assert_eq!(view.scroll_offset, 80);
        assert!(
            view.auto_scroll,
            "reaching the bottom must re-arm auto-scroll"
        );

        // Further down at the bottom is idempotent.
        view.scroll_down(5, 20);
        assert_eq!(view.scroll_offset, 80);
        assert!(view.auto_scroll);

        // Up beyond the top clamps at zero and stays unpinned.
        view.scroll_up(1000);
        assert_eq!(view.scroll_offset, 0);
        assert!(!view.auto_scroll);
    }

    #[test]
    fn test_scroll_down_bottom_before_render_is_idempotent() {
        // Before the first render `last_total` is 0: the view cannot scroll
        // past a bottom edge it does not know yet — scroll_down re-arms
        // auto-scroll and stays put instead of drifting the offset.
        let mut view = ChatView::new();
        view.push(ChatCell::UserMessage("hello".into()));
        view.scroll_down(3, 20);
        assert_eq!(view.scroll_offset, 0);
        assert!(view.auto_scroll);
    }

    #[test]
    fn test_update_heights() {
        let mut view = ChatView::new();
        view.push(ChatCell::UserMessage("hello".into()));
        view.push(ChatCell::AssistantMessage("world".into()));
        let (p, l) = test_ctx();
        let ctx = make_ctx(&p, &l);
        view.update_heights(80, &ctx);
        assert_eq!(view.cell_heights.len(), 2);
        assert!(view.cell_heights.end(0) > 0);
        assert!(view.cell_heights.end(1) > view.cell_heights.start(1));
    }

    #[test]
    fn test_user_message_last_line_rendered_when_top_scrolled_off() {
        // Regression: a tall UserMessage whose top is scrolled past the
        // viewport must still render its last text line (the "big paste
        // drops its last line" bug — padding rows were double-counted).
        let mut view = ChatView::new();
        let text = (0..30)
            .map(|i| format!("line-{i}"))
            .collect::<Vec<_>>()
            .join("\n");
        view.push(ChatCell::UserMessage(text.into()));
        view.push(ChatCell::AssistantMessage("reply".into()));

        // Window of 12 rows: auto-scroll pins to bottom, so the top of the
        // 32-row user message (30 text + 2 padding) is scrolled off.
        let buf = render_view(&mut view, 40, 12);
        let rendered = buffer_text(&buf);
        assert!(
            rendered.contains("line-29"),
            "last text line must survive top-scroll clipping:\n{rendered}"
        );
        assert!(
            rendered.contains("line-22"),
            "first visible text line must be rendered:\n{rendered}"
        );
    }

    #[test]
    fn test_user_message_last_line_rendered_when_cell_taller_than_window() {
        // A single UserMessage taller than the whole window: pinned to
        // bottom, its last line must be the row above the bottom padding.
        let mut view = ChatView::new();
        let text = (0..50)
            .map(|i| format!("row-{i}"))
            .collect::<Vec<_>>()
            .join("\n");
        view.push(ChatCell::UserMessage(text.into()));

        let buf = render_view(&mut view, 40, 10);
        let rendered = buffer_text(&buf);
        assert!(
            rendered.contains("row-49"),
            "last line must render when the cell alone overflows the window:\n{rendered}"
        );
    }

    #[test]
    fn test_user_message_fully_visible_renders_all_lines() {
        // Fully visible cell (no scroll into it): all lines render and
        // keep the 1-row top/bottom padding.
        let mut view = ChatView::new();
        view.push(ChatCell::UserMessage("first\nsecond\nthird".into()));

        let buf = render_view(&mut view, 40, 10);
        let rendered = buffer_text(&buf);
        for line in ["first", "second", "third"] {
            assert!(rendered.contains(line), "missing {line}:\n{rendered}");
        }
        // Top padding: row 0 of the cell must be blank (background only).
        let first_row = rendered.lines().next().unwrap_or("");
        assert!(
            first_row.trim().is_empty(),
            "top padding row should be blank, got: {first_row:?}"
        );
    }

    /// Follow contract: pinned → new content follows; scrolled up → the
    /// reader is never yanked back; back at the bottom → follow re-armed.
    /// Every scrolling entry (wheel, keyboard, jumps) shares this state.
    #[test]
    fn test_follow_contract_across_new_content() {
        let mut view = ChatView::new();
        for i in 0..20 {
            view.push(ChatCell::AssistantMessage(format!("msg {i}")));
        }
        render_view(&mut view, 40, 10);
        let bottom = view.scroll_offset;
        assert!(view.is_at_bottom(), "a fresh view follows the bottom");

        // Scrolling up leaves the bottom edge → reading history.
        view.scroll_up(3);
        render_view(&mut view, 40, 10);
        let reading = view.scroll_offset;
        assert_eq!(reading, bottom - 3);
        assert!(!view.is_at_bottom());

        // New content streams in: the viewport must not move.
        for i in 20..30 {
            view.push(ChatCell::AssistantMessage(format!("msg {i}")));
        }
        render_view(&mut view, 40, 10);
        assert_eq!(
            view.scroll_offset, reading,
            "streaming content must not yank the reader back to the bottom"
        );
        assert!(!view.is_at_bottom());

        // Scrolling back to the bottom re-arms follow.
        view.scroll_down(1000, 10);
        assert!(view.is_at_bottom(), "reaching the bottom re-arms follow");
        for i in 30..40 {
            view.push(ChatCell::AssistantMessage(format!("msg {i}")));
        }
        let buf = render_view(&mut view, 40, 10);
        assert!(view.is_at_bottom());
        assert_eq!(
            view.scroll_offset,
            view.content_height() - 10,
            "the re-armed view is pinned to the new bottom edge"
        );
        let rendered = buffer_text(&buf);
        assert!(
            rendered.contains("msg 39"),
            "followed content must be visible:\n{rendered}"
        );
    }

    /// `scroll_to` (the scrollbar's track click / thumb drag) is an absolute
    /// offset entry, but it obeys the same follow contract as the relative
    /// ones: leaving the bottom starts reading, reaching it re-arms follow.
    #[test]
    fn test_scroll_to_follows_the_shared_contract() {
        let mut view = ChatView::new();
        for i in 0..20 {
            view.push(ChatCell::AssistantMessage(format!("msg {i}")));
        }
        render_view(&mut view, 40, 10);
        let bottom = view.content_height() - 10;
        assert!(view.is_at_bottom());

        // Anywhere above the bottom → reading.
        view.scroll_to(5, 10);
        assert_eq!(view.scroll_position(), 5);
        assert!(!view.is_at_bottom(), "a jump off the bottom starts reading");
        for i in 20..30 {
            view.push(ChatCell::AssistantMessage(format!("msg {i}")));
        }
        render_view(&mut view, 40, 10);
        assert_eq!(view.scroll_position(), 5, "streaming must not pull it back");

        // The bottom edge re-arms follow, exactly like scrolling down to it.
        view.scroll_to(bottom + 100, 10);
        assert_eq!(view.scroll_position(), view.content_height() - 10);
        assert!(view.is_at_bottom(), "the bottom edge re-arms follow");
        for i in 30..40 {
            view.push(ChatCell::AssistantMessage(format!("msg {i}")));
        }
        render_view(&mut view, 40, 10);
        assert!(view.is_at_bottom());
        assert_eq!(view.scroll_position(), view.content_height() - 10);
    }

    /// Content that fits: `scroll_to` is a no-op at offset 0 and the view
    /// stays in the follow state (there is no "reading" position to hold).
    #[test]
    fn test_scroll_to_clamps_when_the_content_fits() {
        let mut view = ChatView::new();
        view.push(ChatCell::AssistantMessage("short".into()));
        render_view(&mut view, 40, 10);
        view.scroll_to(7, 10);
        assert_eq!(view.scroll_position(), 0);
        assert!(view.is_at_bottom());
    }

    /// The render pass must record the content height so `scroll_down`
    /// can detect the bottom edge between renders.
    #[test]
    fn test_last_total_recorded_after_render() {
        let mut view = ChatView::new();
        for i in 0..20 {
            view.push(ChatCell::AssistantMessage(format!("msg {i}")));
        }
        let buf = render_view(&mut view, 40, 10);
        assert!(
            view.last_total > 10,
            "content height must be recorded from the render: {}",
            view.last_total
        );
        // Pinned view shows the trailing content.
        let rendered = buffer_text(&buf);
        assert!(
            rendered.contains("msg 19"),
            "last message should be visible when pinned to bottom:\n{rendered}"
        );
    }

    #[test]
    fn test_unfollow_freezes_the_pin_and_scroll_down_rearms_it() {
        let mut view = ChatView::new();
        view.push(ChatCell::UserMessage("hello".into()));
        let band = Rect::new(0, 0, 30, 4);
        let _ = render_view_in(&mut view, Rect::new(0, 0, 30, 4), band);
        assert!(view.is_at_bottom());

        view.unfollow();
        assert!(!view.is_at_bottom(), "the drag froze the follow state");

        // Still at the bottom edge → `scroll_down(0, …)` re-arms without moving.
        let before = view.scroll_position();
        view.scroll_down(0, band.height as usize);
        assert_eq!(view.scroll_position(), before);
        assert!(view.is_at_bottom(), "release at the bottom re-arms follow");
    }

    /// 刷光排帧的视口门控（这套几何判断归 viewport 层 ——
    /// 内容模型不读 `geometry` / `cell_heights`）。
    #[test]
    fn reasoning_sweep_deadline_parks_when_idle_or_off_screen() {
        use crate::config::rendering::ThinkingMode;
        use std::time::Instant;

        let (p, l) = test_ctx();
        let ctx = CellContext {
            palette: &p,
            thinking_mode: ThinkingMode::Hidden,
            thinking_expanded: None,
            layout: &l,
            images: crate::render::markdown::ImageOpts::off(),
        };
        let mut view = ChatView::new();
        let now = Instant::now();
        assert_eq!(
            view.reasoning_sweep_deadline(now),
            None,
            "没有活跃块就 park"
        );

        view.append_to_last_thinking_at("reasoning", now);
        // 还没画过帧（没有几何 / 高度）：也 park。
        assert_eq!(view.reasoning_sweep_deadline(now), None, "不可见就 park");

        // 画一帧的等价物：缓存高度 + 写几何（widget 在渲染时做这两件事）。
        view.update_heights(80, &ctx);
        view.geometry = super::super::ChatGeometry {
            area: Rect::new(0, 0, 80, 24),
            scroll_offset: 0,
        };
        let deadline = view
            .reasoning_sweep_deadline(now)
            .expect("可见的活跃块应排帧");
        assert!(deadline > now, "截止时刻必须严格在未来");

        // 滚出视口：park（看不见的动画不花钱）——滚回来又排上。
        let height = view.cell_heights.end(0);
        view.geometry.scroll_offset = height + 10;
        assert_eq!(
            view.reasoning_sweep_deadline(now),
            None,
            "块滚出视口即 park"
        );
        view.geometry.scroll_offset = 0;
        assert!(
            view.reasoning_sweep_deadline(now).is_some(),
            "滚回视口应重新排帧"
        );

        // 冻结后 park。
        view.finish_active_thinking(now);
        assert_eq!(view.reasoning_sweep_deadline(now), None, "冻结即 park");
    }

    /// `cell_top_line` 报的是**最近一帧**量到的位置（含 header 那几行）；首帧之前、
    /// 以及还没量过的格给 `None` —— 调用方据此不猜坐标。
    #[test]
    fn cell_top_line_adds_the_header_and_refuses_unmeasured_cells() {
        let mut view = ChatView::new();
        assert_eq!(view.cell_top_line(0), None, "no cells at all");

        view.push(ChatCell::SystemMessage("one".into()));
        assert_eq!(view.cell_top_line(0), None, "not laid out yet");

        view.push(ChatCell::SystemMessage("two".into()));
        view.set_header(vec![Line::from("head")]);
        let _ = render_view(&mut view, 40, 10);
        assert_eq!(
            view.cell_top_line(0),
            Some(1),
            "one header row above the band"
        );
        assert!(
            view.cell_top_line(1).unwrap() > view.cell_top_line(0).unwrap(),
            "the second cell starts below the first"
        );
        assert_eq!(view.cell_top_line(2), None, "past the last cell");

        // 刚追加、还没渲染的一格：高度表还没覆盖到它 → 仍然 `None`。
        view.push(ChatCell::SystemMessage("three".into()));
        assert_eq!(view.cell_top_line(2), None);
    }
}
