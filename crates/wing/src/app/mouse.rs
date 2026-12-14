//! Mouse routing — one declaration of who owns a pointer gesture.
//!
//! Each pointer channel is declared here:
//!
//! * [`App::pointer_owner`] walks [`POINTER_PRIORITY`] — the **one** place where the order (scrollbar
//!   → sidebar → composer → chat band → status bar) is written down. A press is offered to each owner in turn
//!   and the first claim wins;
//! * the wheel scrolls the sidebar under the pointer, the `/btw` card under the pointer, and the
//!   chat view elsewhere (a pointer over the card never reaches the chat);
//! * hover belongs to the overlay scrollbar alone (it is the only thing that reacts to motion);
//! * a drag / release does **not** re-pick an owner: it goes back to the region the press started in
//!   (see [`super::selection_session`]), so a pointer that wanders out of the region keeps producing
//!   coordinates in the space the gesture began in;
//! * the status bar owns two targets of its own row — the session id (click = copy the full id) and
//!   the pin face (click = toggle the session's pin tag). Both are claims on the *last frame's* recorded
//!   regions ([`crate::ui::status_bar::StatusBarRegions`]), so a click always lands on what was drawn.
//!
//! Call directions: the run loop calls [`App::handle_mouse`] and turns the [`MouseOutcome`] into a
//! frame request; this module calls the composer / chat selection handlers of the selection lane and
//! the modal lane's [`App::composer_pointer_blocked`] / [`App::background_pointer_blocked`] guards (it
//! does not re-derive "is a modal up?" on its own).

use crate::ui::scrollbar;
use crate::ui::scrollbar::ScrollbarGeometry;
use crate::ui::selection::SelectionRegion;

use ratatui::layout::Position;

use super::App;
use super::frame::AsideGeometry;

/// How a handled mouse event wants the next frame to happen.
///
/// The wheel, a press and a release are one-shot user actions: they draw
/// immediately (like keys do, bypassing the frame gate). A drag is a *flood* —
/// a touchpad emits motion far above the frame rate, and each drag frame
/// re-snapshots the visible rows — so it is coalesced by the frame gate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum MouseOutcome {
    /// Nothing visible changed; no redraw.
    Ignored,
    /// The view changed, but the redraw can wait for the frame gate.
    Coalesced,
    /// Direct user action — draw right away.
    Immediate,
}

/// An owner a pointer gesture can belong to.
///
/// The owner list of a gesture is [`POINTER_PRIORITY`]; the enum carries no
/// state of its own — the claim (and the geometry it claims through) is asked
/// of the live frame each time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum PointerOwner {
    /// The overlay scrollbar: it overprints the chat band's last column, so it
    /// has to see the event before the band does.
    Scrollbar,
    SessionSidebar,
    /// The composer block places the cursor according to the modal pointer guard.
    Composer,
    /// The chat band: it keeps its drag-to-copy contract and the link click.
    Chat,
    /// 状态栏：只认领会话 ID 段与 pin 那一块（这一行其余位置——品牌 / 模型 /
    /// 用量 / 连接点——不认领指针）。
    StatusBar,
}

/// The order a pointer gesture is offered to the owners.
///
/// **The declaration order is the priority order** — this array is the single
/// place where it is written down, and [`App::pointer_owner`] is its only
/// reader. Moving a line here moves the priority for presses; nothing else in
/// the app encodes it.
pub(super) const POINTER_PRIORITY: [PointerOwner; 5] = [
    PointerOwner::Scrollbar,
    PointerOwner::SessionSidebar,
    PointerOwner::Composer,
    PointerOwner::Chat,
    // 状态栏使用独立的一行。
    PointerOwner::StatusBar,
];

impl PointerOwner {
    /// Whether this owner claims the position in the current frame state.
    ///
    /// Every claim reads the last frame's geometry ([`super::frame`]) and the
    /// live widget state; none of them mutates anything — the press handler
    /// does that once, after the chain has picked a winner.
    fn claims(self, app: &App, column: u16, row: u16) -> bool {
        // 设置面板是**浮层模态**：卡片四周的聊天还看得见，但它不是可交互的表面
        // （见 [`App::background_pointer_blocked`]）。背景认领一律先过这道门。
        if app.background_pointer_blocked() {
            return false;
        }
        match self {
            PointerOwner::Scrollbar => app.scrollbar_at(column, row).is_some(),
            PointerOwner::SessionSidebar => app.sidebar_contains(column, row),
            // The composer sits below the chat band, and it is claimed only
            // while no modal owns the keyboard: the ask panel / model picker /
            // visible popup are typing into the draft, and placing a cursor or
            // copying a fragment under them would race that flow.
            PointerOwner::Composer => {
                app.composer_contains(column, row) && !app.composer_pointer_blocked()
            }
            PointerOwner::Chat => app.chat.contains_screen(column, row),
            PointerOwner::StatusBar => app.status_bar_hit(column, row).is_some(),
        }
    }
}

/// 状态栏上认领指针的两处。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum StatusBarHit {
    /// 会话 ID 段（点击 = 复制完整 ID）。
    SessionId,
    /// pin 那整块（点击 = 切换 pin；宽度 = 那块面的列数，见 `ui::status_bar`）。
    Pin,
}

impl App {
    fn sidebar_contains(&self, column: u16, row: u16) -> bool {
        self.session_sidebar
            .frame
            .area
            .contains(Position::new(column, row))
    }

    /// The owners that claim this position, in [`POINTER_PRIORITY`] order.
    ///
    /// The frame uses disjoint hit regions, including a gutter for the chat scrollbar.
    /// The pointer ordering and frame hits are asserted in `app::tests::frame`.
    pub(super) fn pointer_chain(
        &self,
        column: u16,
        row: u16,
    ) -> impl Iterator<Item = PointerOwner> {
        POINTER_PRIORITY
            .into_iter()
            .filter(move |owner| owner.claims(self, column, row))
    }

    /// The owner of a pointer gesture at this position (`None` = nobody claims
    /// it, e.g. the status bar) — the head of [`Self::pointer_chain`].
    pub(super) fn pointer_owner(&self, column: u16, row: u16) -> Option<PointerOwner> {
        self.pointer_chain(column, row).next()
    }

    /// Handle a mouse event, reporting how the next frame should happen.
    ///
    /// See the module docs for the four channels; the press path is the only
    /// one that consults the priority chain (a drag / release belongs to the
    /// region the press claimed).
    pub(super) fn handle_mouse(&mut self, mouse: crossterm::event::MouseEvent) -> MouseOutcome {
        use crossterm::event::MouseButton;
        use crossterm::event::MouseEventKind;

        match mouse.kind {
            MouseEventKind::ScrollUp | MouseEventKind::ScrollDown => {
                if self.session_sidebar.is_resizing() {
                    return MouseOutcome::Ignored;
                }
                self.session_sidebar.cancel_press();
                let down = mouse.kind == MouseEventKind::ScrollDown;
                if self.sidebar_contains(mouse.column, mouse.row) {
                    return if PointerOwner::SessionSidebar.claims(self, mouse.column, mouse.row) {
                        self.session_sidebar.scroll(down)
                    } else {
                        MouseOutcome::Ignored
                    };
                }
                // `/btw` 卡片：指针在卡片上时滚轮只滚卡片正文（不够滚也把事件吃掉，
                // 不穿透去滚聊天 —— 指针下是卡片，不是聊天带）。
                if let Some(geom) = self.geometry.aside_at(mouse.column, mouse.row) {
                    return self.scroll_aside(down, geom);
                }
                if down {
                    self.chat
                        .scroll_down(super::WHEEL_SCROLL_LINES, self.geometry.chat_height());
                } else {
                    self.chat.scroll_up(super::WHEEL_SCROLL_LINES);
                }
                MouseOutcome::Immediate
            }
            // Hover belongs to the overlay scrollbar alone — it is the only
            // thing that reacts to motion today.
            MouseEventKind::Moved => self.hover_scrollbar(mouse.column, mouse.row),
            MouseEventKind::Down(MouseButton::Left) => self.mouse_press(mouse.column, mouse.row),
            MouseEventKind::Drag(MouseButton::Left) => {
                if let Some(outcome) = self.resize_sidebar_to(mouse.column) {
                    return outcome;
                }
                self.session_sidebar.cancel_press();
                // An in-flight bar drag owns the motion; everything else is
                // the selection's flood — a drag, so coalesced by the gate.
                if self.scrollbar.dragging {
                    return self.drag_scrollbar(mouse.row);
                }
                if self.mouse_drag(mouse.column, mouse.row) {
                    MouseOutcome::Coalesced
                } else {
                    MouseOutcome::Ignored
                }
            }
            MouseEventKind::Up(MouseButton::Left) => {
                if self.scrollbar.dragging {
                    return self.release_scrollbar(mouse.column, mouse.row);
                }
                self.sidebar_release(Position::new(mouse.column, mouse.row))
                    .unwrap_or_else(|| self.mouse_release(mouse.column, mouse.row))
            }
            _ => MouseOutcome::Ignored,
        }
    }

    /// Left press: hand the position to the first owner in
    /// [`POINTER_PRIORITY`] that claims it.
    ///
    /// A press off the bar also drops whatever hover / drag look the bar kept
    /// — the same cleanup a focus loss performs — so the outcome cannot be the
    /// region's alone: the repaint the bar asks for wins over the selection's
    /// "nothing to see" verdict.
    fn mouse_press(&mut self, column: u16, row: u16) -> MouseOutcome {
        self.session_sidebar.cancel_press();
        self.session_sidebar.cancel_resize();
        let owner = self.pointer_owner(column, row);
        // The bar first: its column overprints the chat band, so grabbing the
        // grip under the pointer is the only way to drag it. The claim is
        // consumed once — the geometry it was made through is the one grabbed —
        // and a bar that is gone by now (a frame moved under the claim) degrades
        // to "nothing claimed": this is an event path, not a place to panic.
        if owner == Some(PointerOwner::Scrollbar) {
            return match self.scrollbar_at(column, row) {
                Some(geom) => self.grab_scrollbar(&geom, row),
                None => MouseOutcome::Ignored,
            };
        }
        // A press off the bar also drops whatever hover / drag look the bar kept
        // — the same cleanup a focus loss performs — so the outcome cannot be
        // the region's alone: the repaint the bar asks for wins over the
        // selection's "nothing to see" verdict.
        let bar_repaint = self.clear_scrollbar_interaction();
        let outcome = match owner {
            Some(PointerOwner::SessionSidebar) => self.sidebar_press(Position::new(column, row)),
            Some(PointerOwner::Composer) => self.composer_press(column, row),
            Some(PointerOwner::Chat) => self.chat_selection_press(column, row),
            Some(PointerOwner::StatusBar) => self.status_bar_press(column, row),
            // `Scrollbar` returned above; `None` = nobody claims the position
            // (popups and the rest of the status bar) — like hover, it
            // changes nothing.
            Some(PointerOwner::Scrollbar) | None => MouseOutcome::Ignored,
        };
        match outcome {
            MouseOutcome::Ignored if bar_repaint => MouseOutcome::Immediate,
            outcome => outcome,
        }
    }

    /// Drag: extend the selection in the region it started in.
    ///
    /// The pointer is mapped into *that* region's space (clamped to its band,
    /// see the region handlers), so a drag that leaves the region keeps
    /// producing meaningful coordinates instead of switching spaces.
    pub(super) fn mouse_drag(&mut self, column: u16, row: u16) -> bool {
        match self.selection.region() {
            Some(SelectionRegion::Composer) => self.composer_drag(column, row),
            // `None` means no press is active (a stray drag), and the chat
            // handler reports that the same way.
            Some(SelectionRegion::Chat) | None => self.chat_selection_drag(column, row),
        }
    }

    /// Release: finish the selection and copy whatever it covered.
    ///
    /// The fingerprint is re-checked here as well: a structural change can
    /// land in the same loop iteration (the intent runs right after the draw),
    /// so a release must never copy from content that no longer matches the
    /// coordinates the anchor was taken in.
    fn mouse_release(&mut self, column: u16, row: u16) -> MouseOutcome {
        // The session's one invalidation rule; a release with no press in
        // flight is a no-op (`region()` is then `None`).
        if self
            .selection
            .needs_abort(|region| self.selection_fingerprint(region))
        {
            self.cancel_selection();
            return MouseOutcome::Immediate;
        }
        match self.selection.region() {
            Some(SelectionRegion::Composer) => self.composer_release(column, row),
            Some(SelectionRegion::Chat) => self.chat_selection_release(column, row),
            None => MouseOutcome::Ignored,
        }
    }

    /// Whether a screen position lies inside the composer's rect of the last
    /// frame.
    ///
    /// The named seam of the [`PointerOwner::Composer`] claim, which is
    /// `composer_contains(…) && !composer_pointer_blocked()` — the position half
    /// here, the modal guard from the modal lane.
    pub(super) fn composer_contains(&self, column: u16, row: u16) -> bool {
        self.geometry.composer_contains(column, row)
    }

    /// 状态栏上命中的格子——读的是**本帧**绘制时记录的命中区
    /// （[`crate::ui::status_bar::StatusBarRegions`]），没画出来 = 不可点。
    pub(super) fn status_bar_hit(&self, column: u16, row: u16) -> Option<StatusBarHit> {
        let regions = self.geometry.status_regions();
        let within = |rect: Option<ratatui::layout::Rect>| {
            rect.is_some_and(|rect| {
                rect.width > 0
                    && rect.height > 0
                    && column >= rect.x
                    && column < rect.right()
                    && row >= rect.y
                    && row < rect.bottom()
            })
        };
        if within(regions.session_id) {
            Some(StatusBarHit::SessionId)
        } else if within(regions.pin) {
            Some(StatusBarHit::Pin)
        } else {
            None
        }
    }

    /// 状态栏按下的动作：ID = 复制完整 ID；pin 那整块 = 切换 pin。
    ///
    /// 点击本身不改变画面（复制会亮一条 toast、pin 以服务端回读的标签为准），
    /// 所以两条路径都只**投递 intent**、不要求立即重绘——intent 执行后的
    /// `mark_dirty` 会带来那一帧。
    fn status_bar_press(&mut self, column: u16, row: u16) -> MouseOutcome {
        match self.status_bar_hit(column, row) {
            Some(StatusBarHit::SessionId) => {
                // 复制的**永远**是完整 ID（窄终端画的是退化形态）。
                if let Some(id) = self.session_id() {
                    self.push_intent(super::AppIntent::CopyToClipboard(id.to_owned()));
                }
            }
            Some(StatusBarHit::Pin) => {
                self.push_intent(super::AppIntent::SetSessionPin {
                    pinned: !self.status.pinned,
                });
            }
            None => {}
        }
        MouseOutcome::Ignored
    }

    /// 滚轮落在 `/btw` 卡片上：只滚卡片正文（[`WHEEL_SCROLL_LINES`](super::WHEEL_SCROLL_LINES) 行）。
    ///
    /// 视图真的动了才 `Immediate`（一次直接的滚轮动作要立刻出帧）；内容不够滚 /
    /// 已经到头 → `Ignored`（没变化，不重绘）——两种情况都不把事件交给聊天。
    /// 卡片刚被关掉、这一帧还没重画时同理（屏幕上矩形还在，但没有可滚的东西）。
    fn scroll_aside(&mut self, down: bool, geom: AsideGeometry) -> MouseOutcome {
        let Some(card) = self.aside.as_mut() else {
            return MouseOutcome::Ignored;
        };
        let rows = super::WHEEL_SCROLL_LINES;
        let moved = if down {
            card.scroll_down(rows, geom.total_lines, geom.rect.height)
        } else {
            card.scroll_up(rows, geom.total_lines, geom.rect.height)
        };
        if moved {
            self.mark_dirty();
            MouseOutcome::Immediate
        } else {
            MouseOutcome::Ignored
        }
    }

    /// Grab the bar at a pressed row: the track jumps there, and the grip is
    /// taken at that same row so the drag that follows keeps it — the thumb
    /// stays under the pointer for the whole gesture (a press on the thumb
    /// itself is therefore a no-op: it keeps the position it already has).
    ///
    /// The grab also lights the bar up: "the user is manipulating the bar" is
    /// the visual contract, and without any-motion reporting (multiplexers)
    /// the press is the only event that can say so.
    fn grab_scrollbar(&mut self, geom: &ScrollbarGeometry, row: u16) -> MouseOutcome {
        let was_active = self.scrollbar.is_active();
        self.scrollbar.dragging = true;
        self.scrollbar.hovered = true;
        self.scrollbar.grip = scrollbar::grip_at(geom, row);
        if self.scroll_to_row(geom, row) || !was_active {
            MouseOutcome::Immediate
        } else {
            MouseOutcome::Ignored
        }
    }

    /// Drag with the grip held: re-target continuously so the thumb keeps
    /// following the pointer 1:1 (the mapping is proportional, see
    /// [`scrollbar::offset_for_row`]). The column is ignored on purpose — the
    /// row is what maps onto the track, so a drag that wanders off the bar
    /// still scrolls.
    fn drag_scrollbar(&mut self, row: u16) -> MouseOutcome {
        let Some(geom) = self.scrollbar_geometry() else {
            // The bar vanished mid-drag (the content stopped overflowing):
            // the interaction state cannot outlive it.
            return if self.clear_scrollbar_interaction() {
                MouseOutcome::Coalesced
            } else {
                MouseOutcome::Ignored
            };
        };
        if self.scroll_to_row(&geom, row) {
            // A drag is a flood of motion events — coalesced by the frame gate.
            MouseOutcome::Coalesced
        } else {
            MouseOutcome::Ignored
        }
    }

    /// Release ends the bar drag; the pointer stays where it was released, so
    /// the hover look follows it.
    fn release_scrollbar(&mut self, column: u16, row: u16) -> MouseOutcome {
        self.scrollbar.dragging = false;
        self.scrollbar.hovered = self.scrollbar_at(column, row).is_some();
        MouseOutcome::Immediate
    }

    /// Pointer motion: the overlay scrollbar is the only hover owner.
    ///
    /// A hover that stays put reports nothing at all — motion is a flood, and
    /// an event that changes nothing must not wake the frame gate.
    fn hover_scrollbar(&mut self, column: u16, row: u16) -> MouseOutcome {
        let Some(geom) = self.scrollbar_geometry() else {
            // No bar this frame (content fits, or nothing has been drawn yet):
            // drop any stale look now instead of waiting for the next draw.
            return if self.clear_scrollbar_interaction() {
                MouseOutcome::Coalesced
            } else {
                MouseOutcome::Ignored
            };
        };
        let hovered = scrollbar::hit(&geom, column, row);
        if hovered == self.scrollbar.hovered {
            return MouseOutcome::Ignored;
        }
        self.scrollbar.hovered = hovered;
        MouseOutcome::Coalesced
    }

    /// Geometry of the overlay scrollbar for the current frame state
    /// (`None` = content fits, or nothing has been drawn yet).
    pub(super) fn scrollbar_geometry(&self) -> Option<ScrollbarGeometry> {
        self.geometry
            .scrollbar(self.chat.content_height(), self.chat.scroll_position())
    }

    /// The bar as a claim on a pointer position, read through the frame's
    /// geometry (see [`super::frame::FrameGeometry::scrollbar_at`]).
    pub(super) fn scrollbar_at(&self, column: u16, row: u16) -> Option<ScrollbarGeometry> {
        self.geometry.scrollbar_at(
            self.chat.content_height(),
            self.chat.scroll_position(),
            column,
            row,
        )
    }

    /// Move the chat to the position under a pointer row, through the shared
    /// follow contract (see `ChatView::scroll_to`). Returns whether anything
    /// visible changed, so the 16ms frame gate can be bypassed only when the
    /// view really moved.
    fn scroll_to_row(&mut self, geom: &ScrollbarGeometry, row: u16) -> bool {
        let target = scrollbar::offset_for_row(geom, row, self.scrollbar.grip);
        let before = (self.chat.scroll_position(), self.chat.is_at_bottom());
        self.chat.scroll_to(target, geom.viewport_height);
        before != (self.chat.scroll_position(), self.chat.is_at_bottom())
    }

    /// Drop hover / drag state (content stopped overflowing, a press missed
    /// the bar, or the window lost focus). Returns whether it changed.
    pub(super) fn clear_scrollbar_interaction(&mut self) -> bool {
        self.scrollbar.clear()
    }
}
