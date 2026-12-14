//! The last frame's geometry — the contract every input path reads.
//!
//! `draw` **records** what it laid out (the whole terminal area, the chat band, the composer
//! block and the `/btw` card); the mouse, the selection, the keyboard's page keys and the
//! composer's editing width **consume** that record. Nothing else may rely on "which field `draw`
//! happened to fill in" — hit testing a pointer between frames is a query about the frame the user
//! is pointing at, and that frame is this value.
//!
//! Two kinds of facts, deliberately kept apart:
//!
//! * **recorded** — the rects above. They are the frame's layout, so they only change when a new
//!   frame is drawn;
//! * **derived** — anything that follows the *content* (the scrollbar's thumb position, which tracks
//!   the chat's content height and scroll offset). Those are computed from the recorded band plus
//!   live state at query time, so a drag that scrolls the view between two frames still hit-tests
//!   against the position the bar has right now (see [`FrameGeometry::scrollbar`]).
//!
//! The chat's *own* rect (the band minus the scrollbar gutter, plus the scroll offset it was rendered
//! with) is recorded by [`crate::ui::chat_view`] itself and read back through `ChatView::geometry` /
//! `contains_screen`: one fact, one writer.
//!
//! **One draw writes this in three places** — the terminal area at the top of the pass (the
//! selection fingerprint must see the *new* width), the chat band after the layout, the composer
//! block when the input widget is rendered (the cancellation path must still see the *old* band
//! height). A draw that fails halfway therefore leaves a mixed frame; no reader can observe a frame
//! that was not drawn to completion anyway.

use ratatui::layout::Rect;

use crate::ui::scrollbar;
use crate::ui::scrollbar::ScrollbarGeometry;

/// Terminal width assumed before the first frame is drawn.
///
/// The run loop draws before it can deliver a key or a mouse event, so nothing
/// in production reads the geometry of a frame that was never drawn. The
/// composer's editor is driven without one in the tests, though, and it needs a
/// width to wrap against — the same assumption lives in
/// [`crate::ui::input_area::chrome::UNFRAMED_WIDTH`], which the editor reads
/// for itself, so both sides of "no frame yet" describe one editor. It only
/// ever fills [`FrameGeometry::width`]: the assumed frame's height is not read
/// by any query (see [`FrameGeometry::default`]).
const UNFRAMED_WIDTH: u16 = crate::ui::input_area::chrome::UNFRAMED_WIDTH;

/// Geometry of the last drawn frame (`Default` = nothing drawn yet).
///
/// [`App::draw`](super::App::draw) is the only writer; the input paths are the
/// readers. See the module docs for what is recorded and what is derived.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct FrameGeometry {
    /// The whole terminal area of the last frame.
    area: Rect,
    /// The conversation column, including its status-bar row.
    main: Rect,
    /// The chat band of the last frame — the viewport **including** the
    /// scrollbar gutter (the bar paints and hit-tests over this rect; the chat
    /// widget itself renders into the band minus the gutter).
    chat_band: Rect,
    /// The composer's card (the floating block's frame) of the last frame.
    composer: Rect,
    /// `/btw` 卡片上一帧**真实画出来**的矩形与正文总行数；`None` = 没有卡片
    /// （关掉了 / 不可绘 / 开屏版式）—— 旧矩形就此失效。
    aside: Option<AsideGeometry>,
    /// 状态栏上两处可点区域（会话 ID / pin 星标）——由状态栏自己在绘制时
    /// 回填（"只有画出来才可点"），随后记录到这里。
    status: crate::ui::status_bar::StatusBarRegions,
}

/// 上一帧画出来的 `/btw` 卡片：指针命中要的矩形 + 滚轮算步长要的正文总行数。
///
/// 行数口径在 `ui::aside_card`（`lines` 量与画是同一个函数）；这里只记「那一帧
/// 到底有多少行、画在哪」，供指针侧原样回传，不重新推导。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct AsideGeometry {
    /// 卡片自己的矩形（带内留过边距的那块，不是排版带）。
    pub(super) rect: Rect,
    /// 正文总行数（`AsideCard::lines(…).len()`）。
    pub(super) total_lines: usize,
}

impl Default for FrameGeometry {
    /// The pre-first-frame state: no band, no composer — and a terminal width
    /// of [`UNFRAMED_WIDTH`], see there.
    ///
    /// **The band height falls back to 0** (the `visible_height` field this
    /// replaced started at 20, which is deliberately *not* carried over: 20 was
    /// a guess about a frame that had never been laid out, and a recorded
    /// geometry should not invent one). Any path that reads the viewport height
    /// before the first frame therefore changes meaning with it: the wheel
    /// clamps against a zero-tall viewport (`scroll_down` reaches
    /// `content_height`, `max_scroll == content_height - 0`) and the page keys
    /// step by zero (`page = 0 - 2` saturates). Production cannot reach any of
    /// it — `run_app` draws before it reads an event, and with no content yet
    /// `max_scroll` is 0 either way — so this is a tests-visible contract, and
    /// `app::tests::frame` pins it.
    fn default() -> Self {
        Self {
            area: Rect::new(0, 0, UNFRAMED_WIDTH, 0),
            main: Rect::new(0, 0, UNFRAMED_WIDTH, 0),
            chat_band: Rect::default(),
            composer: Rect::default(),
            aside: None,
            status: crate::ui::status_bar::StatusBarRegions::default(),
        }
    }
}

impl FrameGeometry {
    /// Record the screen and its conversation column for the frame being drawn.
    ///
    /// Called at the top of the draw pass, before anything reads the width —
    /// the selection-invalidation check compares the anchor's width against
    /// **this** frame's, not the previous one's.
    pub(super) fn record_area(&mut self, area: Rect, main: Rect) {
        self.area = area;
        self.main = main;
    }

    pub(super) fn area(&self) -> Rect {
        self.area
    }

    pub(super) fn main_x_and_width(&self) -> (u16, u16) {
        (self.main.x, self.main.width)
    }

    /// Record the chat band this frame laid out.
    pub(super) fn record_chat_band(&mut self, band: Rect) {
        self.chat_band = band;
    }

    /// Record the composer block this frame laid out.
    pub(super) fn record_composer(&mut self, area: Rect) {
        self.composer = area;
    }

    /// Record the `/btw` card this frame really drew (`None` = no card).
    pub(super) fn record_aside(&mut self, aside: Option<AsideGeometry>) {
        self.aside = aside;
    }

    /// The `/btw` card of the last frame (`None` = none was drawn).
    pub(super) fn aside(&self) -> Option<AsideGeometry> {
        self.aside
    }

    /// The card as a claim on a pointer position: the recorded geometry when
    /// the pointer is inside it, `None` when no card was drawn or the pointer
    /// missed it. Same "no geometry, no hit" rule as [`Self::composer_contains`].
    pub(super) fn aside_at(&self, column: u16, row: u16) -> Option<AsideGeometry> {
        let geom = self.aside()?;
        let area = geom.rect;
        (area.width > 0
            && area.height > 0
            && column >= area.x
            && column < area.right()
            && row >= area.y
            && row < area.bottom())
        .then_some(geom)
    }

    /// Record the status bar's pointer regions as they were really drawn.
    pub(super) fn record_status_regions(
        &mut self,
        regions: crate::ui::status_bar::StatusBarRegions,
    ) {
        self.status = regions;
    }

    /// The status bar's pointer regions of the last frame.
    pub(super) fn status_regions(&self) -> crate::ui::status_bar::StatusBarRegions {
        self.status
    }

    /// Terminal width of the last frame.
    pub(super) fn width(&self) -> u16 {
        self.area.width
    }

    /// The chat band of the last frame (for the bar's geometry and hit tests).
    pub(super) fn chat_band(&self) -> Rect {
        self.chat_band
    }

    /// Height of the chat band in rows — the unit the page keys and the wheel
    /// clamp their steps against.
    pub(super) fn chat_height(&self) -> usize {
        self.chat_band.height as usize
    }

    /// The composer block of the last frame.
    ///
    /// The widget records the same rect for its own pointer mapping
    /// ([`crate::ui::input_area::InputArea::rendered_area`]); the two are the
    /// same value by construction (both come from the rect `draw` laid the
    /// input area out into) and `app::tests::frame` asserts they are equal, so
    /// the claim and the mapping can never describe different screens.
    pub(super) fn composer_rect(&self) -> Rect {
        self.composer
    }

    /// Whether a screen position lies inside the composer block of the last
    /// frame.
    ///
    /// A zero-sized rect (nothing drawn yet, or a collapsed composer) accepts
    /// nothing — the same "no geometry, no hit" rule the chat band follows.
    pub(super) fn composer_contains(&self, column: u16, row: u16) -> bool {
        let area = self.composer_rect();
        area.width > 0
            && area.height > 0
            && column >= area.x
            && column < area.right()
            && row >= area.y
            && row < area.bottom()
    }

    /// Geometry of the overlay scrollbar over the recorded band (`None` =
    /// content fits, or nothing has been drawn).
    ///
    /// **Derived, not recorded**: the band, track and column are frame facts,
    /// but the thumb's position follows the chat's *content height and scroll
    /// offset* — quantities a drag moves between two frames. Caching the thumb
    /// would let a hit test disagree with the view it is mapping (the very
    /// "which frame am I pointing at?" bug this contract exists to kill), so
    /// the caller passes the live pair in and gets the geometry of the moment.
    pub(super) fn scrollbar(
        &self,
        content_height: usize,
        scroll_offset: usize,
    ) -> Option<ScrollbarGeometry> {
        scrollbar::geometry(self.chat_band(), content_height, scroll_offset)
    }

    /// The bar as a claim on a pointer position: the geometry when the pointer
    /// is on the bar itself, `None` when there is no bar or the pointer missed
    /// it. Nothing outside the bar is ever the bar's.
    pub(super) fn scrollbar_at(
        &self,
        content_height: usize,
        scroll_offset: usize,
        column: u16,
        row: u16,
    ) -> Option<ScrollbarGeometry> {
        let geom = self.scrollbar(content_height, scroll_offset)?;
        scrollbar::hit(&geom, column, row).then_some(geom)
    }
}
