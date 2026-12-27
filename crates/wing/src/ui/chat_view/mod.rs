//! Chat view — scrollable area for conversation cells.
//!
//! Split into five concerns, each with exactly one home:
//!
//! * **content unit** (`cell`) — [`ChatCell`] and its rendering (what a cell looks like, nothing else)
//!   plus the pending-message wrapper.
//! * **message pictures** (`media`) — a user message's content: text plus the pictures it carries,
//!   rendered as an anchor block per picture when the terminal can draw them, and as one label row
//!   per picture otherwise (one composition, shared by the live and the replayed paths).
//! * **content model** (`model`) — the cells, the pending queue, anchored insertion and every streaming
//!   / by-index mutation. It never reads scroll state or rendering.
//! * **viewport** (`viewport`) — the scroll offset, the follow contract (pinning / freezing), the
//!   per-frame geometry, the height cache refresh and the widget that draws the band. It knows *how
//!   tall* and *where*, not *what* the cells mean.
//! * **frame snapshot & selection** (`frame`) — `FrameSnapshot`, the copy-on-select source: row-level
//!   graphemes captured out of the drawn frame, with that frame's own scroll offset and content width.
//!   Screen ↔ content mapping, highlight painting and text extraction read the snapshot, never the live
//!   buffer.
//! * **links** (`link`) — the per-frame link table ([`FrameLink`] hit boxes), the click hit test,
//!   masking for overlays and the OSC8 injection that makes terminals linkify what the table promises.
//!
//! The scroll bar beside the band is an overlay owned by `ui::scrollbar` + `App`; the height cache
//! lives in `ui::cached_cell`.
//!
//! **Public API**: the split keeps `crate::ui::chat_view::{ChatCell, ChatView, ChatViewWidget,
//! ChatGeometry, FrameLink, PendingMessage}` exactly as they were — names, signatures and paths.
//! `app/**` is not allowed to notice this refactor.
//!
//! Width-aware virtualization: each cell's height comes from [`CachedCell`] (generation-invalidated
//! cache), and the widget walks the cells that intersect the visible window.

mod cell;
mod frame;
mod heights;
mod image;
mod link;
pub(crate) mod media;
mod model;
mod viewport;

#[cfg(test)]
mod test_support;

pub use cell::ChatCell;
pub use cell::PendingMessage;
pub use cell::Submission;
pub(crate) use frame::SelectionFrameCheck;
pub use image::FrameImage;
pub use link::FrameLink;
pub use media::UserMessageBody;
pub use viewport::ChatGeometry;
pub use viewport::ChatViewWidget;

use std::collections::HashSet;
use std::path::PathBuf;

use ratatui::text::Line;

use crate::ui::cached_cell::CachedCell;

use frame::{FrameSnapshot, PendingFrame, RetainedSelection};
use heights::CellHeights;
use link::LinkTable;

/// Scrollable chat view — the viewport the overlay scrollbar (`ui::scrollbar`)
/// tracks (scroll offset + follow state).
///
/// The fields are the state ledger of the four concerns above: the content
/// model (`cells` + `pending`, with their height caches), the viewport
/// (`scroll_offset` / `auto_scroll` / `follow_frozen` / `geometry` /
/// `last_total`), the copy snapshot (`FrameSnapshot`) and the frame's link
/// table (`LinkTable`). Private fields stay reachable from the child
/// modules — that is what lets each concern keep its own `impl ChatView`
/// block without widening the type's visibility.
pub struct ChatView {
    pub(crate) cells: Vec<CachedCell>,
    cell_heights: CellHeights,
    /// Set when a thinking block starts or enters the list. Cleared by the scan that freezes
    /// every active block, and when the transcript is cleared.
    has_active_thinking: bool,
    /// Pending inputs below history, in gateway order followed by optimistic sends.
    pub(crate) pending: Vec<PendingMessage>,
    /// User Message UUIDs projected into this transcript by replay or live commit.
    committed_user_messages: HashSet<String>,
    /// Cached wrap-aware line count per pending message.
    pending_heights: Vec<usize>,
    /// Scroll offset in lines (0 = top).
    pub(crate) scroll_offset: usize,
    /// Whether auto-scroll is active (follow bottom).
    auto_scroll: bool,
    /// Follow is frozen for the duration of a drag selection.
    ///
    /// `auto_scroll = false` alone is not enough: the render re-arms
    /// `auto_scroll` whenever the offset sits at the bottom edge, which is
    /// exactly where a drag on the newest output starts — the very next frame
    /// would undo the freeze. Only the scroll entries (the sole owners of the
    /// follow contract) may lift it.
    follow_frozen: bool,
    /// Header lines (wing logo + MOTD) — always rendered at the top,
    /// scroll with the content. Preserved across `clear()`.
    header_lines: Vec<Line<'static>>,
    /// Total content height (header + cells) from the last render.
    /// Used by `scroll_down` to detect the bottom edge and re-arm
    /// auto-scroll immediately, without waiting for the next render pass.
    pub(crate) last_total: usize,
    /// Full transcript rebuilds invalidate selections and picture placements.
    rebuilds: u64,
    /// Queue reconciliation can move or replace bubbles without changing their count.
    pending_revision: u64,
    /// Esc 此刻会不会打断 turn：`false` = 一张 `/btw` 卡片占着它（先关卡片）。
    ///
    /// 帧外的事实（由 App 经 [`ChatView::set_ask_esc_closes_aside`] 写入），只有 ask
    /// 面板的页脚图例读它：卡片在场时那里写 `Esc closes /btw`，不写 `Esc interrupt`。
    /// 新插入的 ask cell 也照它盖章（`insert_cell`），所以哪条路径推的格子都一致。
    ask_esc_closes_aside: bool,
    /// Ctrl+O 的全局展开覆盖（`None` = 跟随 `rendering.thinking` 的默认）。
    ///
    /// 会话级状态、只由 Ctrl+O 写；渲染期经 `CellContext` 下发（整条
    /// transcript 一起切）。不做 `clear()` 重置：resume / compaction / sync
    /// 重建后模式依然生效。
    thinking_expanded: Option<bool>,
    /// Geometry of the last render (see [`ChatGeometry`]).
    geometry: ChatGeometry,
    /// Links of the last rendered frame, per screen row (absolute columns).
    ///
    /// Rebuilt from scratch on every render: a press lands between frames, so
    /// the hit test has to answer from the frame the user was looking at —
    /// same "WYSIWYG" contract as the selection's row snapshot.
    frame_links: LinkTable,
    /// Pictures of the last rendered frame, in anchor order — the app's paint
    /// pass resolves and draws them (see [`FrameImage`]). Rebuilt from scratch
    /// on every render, like [`ChatView::frame_links`]: a picture the frame did
    /// not lay out must not be painted.
    frame_images: Vec<FrameImage>,
    /// Left padding (columns) of every row of the last rendered frame, in row
    /// order — empty for rows the frame did not draw (the copy reads those as
    /// "no padding"). Rebuilt on every render like the two tables above: what a
    /// row's padding is belongs to the walk that drew it.
    frame_insets: Vec<u16>,
    /// The cells' image paths, concatenated — see [`ChatView::image_candidates`].
    candidates: Vec<PathBuf>,
    /// A committed cell's projected candidate list or position changed.
    candidates_dirty: bool,
    /// Graphemes of the visible chat rows as of the last *drag* frame — the
    /// copy-on-select source (see [`FrameSnapshot`]).
    ///
    /// Copy-on-select is WYSIWYG: the release event lands between frames, so
    /// the text has to be taken from a frame the user was actually looking
    /// at. Refreshed only while a drag is in flight
    /// ([`Self::capture_visible_rows`]), so an idle app pays nothing.
    snapshot: FrameSnapshot,
    retained_selection: Option<RetainedSelection>,
    pending_frame: PendingFrame,
    drawn_header_height: usize,
}

impl ChatView {
    /// 欢迎屏 header 还在视口里吗（顶部若干行没被滚出去）。
    ///
    /// 欢迎屏的常驻 idle 动画靠它门控：滚出去就停摆，滚回来续上 ——
    /// 看不见的东西不花钱。
    pub(crate) fn header_in_view(&self) -> bool {
        self.scroll_offset < self.header_lines.len()
    }

    pub fn new() -> Self {
        Self {
            cells: Vec::new(),
            cell_heights: CellHeights::default(),
            has_active_thinking: false,
            pending: Vec::new(),
            committed_user_messages: HashSet::new(),
            pending_heights: Vec::new(),
            scroll_offset: 0,
            auto_scroll: true,
            follow_frozen: false,
            header_lines: Vec::new(),
            last_total: 0,
            rebuilds: 0,
            pending_revision: 0,
            ask_esc_closes_aside: false,
            thinking_expanded: None,
            geometry: ChatGeometry::default(),
            frame_links: LinkTable::new(),
            frame_images: Vec::new(),
            frame_insets: Vec::new(),
            candidates: Vec::new(),
            candidates_dirty: false,
            snapshot: FrameSnapshot::default(),
            retained_selection: None,
            pending_frame: PendingFrame::default(),
            drawn_header_height: 0,
        }
    }
}

impl Default for ChatView {
    fn default() -> Self {
        Self::new()
    }
}
