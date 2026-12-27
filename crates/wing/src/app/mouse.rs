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
            // The composer sits below the chat band, and it is claimed only while no modal owns the keyboard:
            // the ask panel / model picker / visible popup are typing into the draft, and placing a cursor or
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
        // The bar first: its column overprints the chat band, so grabbing the grip under the pointer is the
        // only way to drag it. The claim is consumed once, and a bar that is gone by now (a frame moved
        // under the claim) degrades to "nothing claimed": this is an event path, not a place to panic.
        if owner == Some(PointerOwner::Scrollbar) {
            return match self.scrollbar_at(column, row) {
                Some(geom) => self.grab_scrollbar(&geom, row),
                None => MouseOutcome::Ignored,
            };
        }
        // A press off the bar also drops whatever hover / drag look the bar kept — the same cleanup a focus
        // loss performs — so the repaint the bar asks for wins over the selection's "nothing to see" verdict.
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
            rect.is_some_and(|rect| rect.contains(Position::new(column, row)))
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
    /// 视图真的动了才 `Immediate`（一次直接的滚轮动作要立刻出帧，与聊天 / 侧栏同一条
    /// 口径）；内容不够滚 / 已经到头 → `Ignored`（没变化，不重绘）——两种情况都不把
    /// 事件交给聊天。卡片刚被关掉、这一帧还没重画时同理（屏幕上矩形还在，但没有可滚
    /// 的东西）。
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

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
mod tests {
    use std::cell::RefCell;
    use std::ffi::OsString;
    use std::fs;
    use std::io;
    use std::os::unix::fs::PermissionsExt;
    use std::path::Path;
    use std::path::PathBuf;
    use std::sync::atomic::AtomicUsize;
    use std::sync::atomic::Ordering;

    use crossterm::event::{KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    use crate::app::{App, AppIntent};
    use crate::config::AppConfig;
    use crate::ui::chat_view::ChatCell;
    use crate::util::open::{Env, OpenPlan, OpenerRunner, open_with};

    const DEFAULT_OPENER: &str = if cfg!(target_os = "macos") {
        "open"
    } else {
        "xdg-open"
    };

    struct Fixture(PathBuf);

    impl Fixture {
        fn new() -> Self {
            static NEXT: AtomicUsize = AtomicUsize::new(0);
            let root = std::env::temp_dir().join(format!(
                "wing mouse open-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed),
            ));
            fs::create_dir(&root).unwrap();
            Self(root)
        }

        fn env(&self) -> Env {
            let bin = self.0.join("bin");
            fs::create_dir(&bin).unwrap();
            Env {
                home: Some(self.0.clone()),
                cwd: self.0.clone(),
                path: vec![bin],
            }
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[derive(Default)]
    struct Recorder(RefCell<Vec<OpenPlan>>);

    impl OpenerRunner for Recorder {
        fn run(&self, plan: &OpenPlan) -> io::Result<()> {
            self.0.borrow_mut().push(plan.clone());
            Ok(())
        }
    }

    fn file_uri(dir: &Path, host: &str, tail: &str) -> String {
        let dir_url = url::Url::from_directory_path(dir).expect("absolute fixture directory");
        format!("file://{host}{}{tail}", dir_url.path())
    }

    fn mouse(kind: MouseEventKind, column: u16, row: u16) -> MouseEvent {
        MouseEvent {
            kind,
            column,
            row,
            modifiers: KeyModifiers::NONE,
        }
    }

    fn link_frame(raw: &str) -> (App, Terminal<TestBackend>, u16, u16, u16) {
        let mut app = App::new("mouse-open-test".into(), AppConfig::default(), None);
        app.clear_welcome();
        let destination = if raw.contains(' ') {
            format!("<{raw}>")
        } else {
            raw.to_owned()
        };
        app.chat.push(ChatCell::AssistantMessage(format!(
            "See [source]({destination}) for details."
        )));
        let mut terminal = Terminal::new(TestBackend::new(80, 15)).unwrap();
        app.draw(&mut terminal).unwrap();
        let [(row, links)] = app.chat.frame_links() else {
            panic!("expected exactly one link row for {raw}");
        };
        let [link] = links.as_slice() else {
            panic!("expected exactly one link span for {raw}");
        };
        let (row, start, end) = (*row, link.start, link.end);
        (app, terminal, row, start, end)
    }

    fn click(raw: &str) -> String {
        let (mut app, mut terminal, row, start, _) = link_frame(raw);
        app.handle_mouse(mouse(MouseEventKind::Down(MouseButton::Left), start, row));
        app.draw(&mut terminal).unwrap();
        app.handle_mouse(mouse(MouseEventKind::Up(MouseButton::Left), start, row));
        match app.drain_intents().as_slice() {
            [AppIntent::OpenLink(target)] => {
                assert_eq!(target, raw);
                target.clone()
            }
            other => panic!("expected one open intent for {raw}, got {other:?}"),
        }
    }

    fn assert_open(raw: &str, env: &Env, program: &str, args: &[OsString]) {
        let runner = Recorder::default();
        open_with(&runner, &click(raw), env).unwrap_or_else(|err| panic!("{raw}: {err}"));
        let seen = runner.0.borrow();
        let [plan] = seen.as_slice() else {
            panic!("{raw}: expected one call, got {seen:?}");
        };
        assert_eq!(plan.program, program, "{raw}");
        assert_eq!(plan.args, args, "{raw}");
    }

    fn run_file_uri_matrix(with_editor: bool) {
        let fixture = Fixture::new();
        let env = fixture.env();
        if with_editor {
            let code = env.path[0].join("code");
            fs::write(&code, "").unwrap();
            fs::set_permissions(&code, fs::Permissions::from_mode(0o755)).unwrap();
        }

        let names = [
            ("a b.rs", "a%20b.rs"),
            ("中文.rs", "%E4%B8%AD%E6%96%87.rs"),
            ("a%20b.rs", "a%2520b.rs"),
            ("tag#L7", "tag%23L7"),
            ("a+b.rs", "a%2Bb.rs"),
            ("main.rs", "main.rs"),
        ];
        let mut failures = Vec::new();
        let mut cases = 0;
        let mut correct = 0;
        let mut missing = 0;
        let mut wrong_path = 0;
        for (index, (name, encoded)) in names.into_iter().enumerate() {
            for with_twin in [false, true] {
                let dir = fixture.0.join(format!("case-{index}-{with_twin}"));
                fs::create_dir(&dir).unwrap();
                let file = dir.join(name);
                fs::write(&file, "target").unwrap();
                if with_twin && encoded != name {
                    fs::write(dir.join(encoded), "literal encoded name").unwrap();
                }
                let expected_path = file.canonicalize().unwrap();

                for host in ["", "localhost"] {
                    for suffix in ["", "#L12C3", ":12:3"] {
                        if suffix.is_empty() && !with_editor {
                            continue;
                        }
                        let raw = file_uri(&dir, host, &format!("{encoded}{suffix}"));
                        let runner = Recorder::default();
                        let result = open_with(&runner, &click(&raw), &env);
                        let recorded = runner.0.into_inner();
                        let (program, args) = if with_editor && !suffix.is_empty() {
                            (
                                "code",
                                vec![
                                    "-g".into(),
                                    format!("{}:12:3", expected_path.display()).into(),
                                ],
                            )
                        } else {
                            (DEFAULT_OPENER, vec![expected_path.as_os_str().to_owned()])
                        };
                        cases += 1;
                        match (result, recorded.as_slice()) {
                            (Ok(_), [plan]) if plan.program == program && plan.args == args => {
                                correct += 1;
                            }
                            (Ok(_), [plan]) => {
                                wrong_path += 1;
                                failures.push(format!(
                                    "{raw}: got {:?} {:?}, expected {program} {args:?}",
                                    plan.program, plan.args,
                                ));
                            }
                            (Err(err), []) if err.to_string().starts_with("no such file:") => {
                                missing += 1;
                                failures.push(format!("{raw}: {err} (zero calls)"));
                            }
                            (result, calls) => {
                                failures.push(format!("{raw}: {result:?}, {calls:?}"))
                            }
                        }
                    }
                }
            }
        }
        let expected_cases = if with_editor { 72 } else { 48 };
        assert_eq!(cases, expected_cases);
        assert_eq!(
            (correct, missing, wrong_path),
            (expected_cases, 0, 0),
            "correct/missing/wrong argv, failures:\n{}",
            failures.join("\n"),
        );
    }

    #[test]
    fn file_uri_clicks_resolve_72_targets() {
        run_file_uri_matrix(true);
    }

    #[test]
    fn file_uri_clicks_resolve_48_targets_without_editor() {
        run_file_uri_matrix(false);
    }

    #[test]
    fn file_uri_click_does_not_open_the_literal_encoded_name() {
        let fixture = Fixture::new();
        let env = fixture.env();
        let literal = fixture.0.join("a%20b.rs");
        fs::write(&literal, "literal encoded name").unwrap();
        let runner = Recorder::default();
        let raw = file_uri(&fixture.0, "", "a%20b.rs");
        let err = open_with(&runner, &click(&raw), &env).unwrap_err();
        assert!(err.to_string().contains("a b.rs"), "{err}");
        assert!(err.to_string().starts_with("no such file:"), "{err}");
        assert!(runner.0.borrow().is_empty());

        let canonical = literal.canonicalize().unwrap();
        let args = [canonical.into_os_string()];
        for raw in ["./a%20b.rs", "~/a%20b.rs", literal.to_str().unwrap()] {
            assert_open(raw, &env, DEFAULT_OPENER, &args);
        }
    }

    #[test]
    fn file_uri_path_decoding_preserves_other_link_semantics() {
        let fixture = Fixture::new();
        let env = fixture.env();
        let dir = fixture.0.join("a b/中文");
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("a+b:12");
        fs::write(&file, "target").unwrap();
        let raw = file_uri(&fixture.0, "LOCALHOST", "a%20b/%e4%b8%ad%e6%96%87/a+b%3a12");
        assert_open(
            &raw,
            &env,
            DEFAULT_OPENER,
            &[file.canonicalize().unwrap().into_os_string()],
        );

        let raw = "https://example.invalid/a%20b#L12C3";
        assert_open(raw, &env, DEFAULT_OPENER, &[raw.into()]);
    }

    #[test]
    fn file_uri_drag_selects_link_text_without_opening() {
        let (mut app, mut terminal, row, start, end) = link_frame("file:///fixture/a%20b.rs");
        app.handle_mouse(mouse(MouseEventKind::Down(MouseButton::Left), start, row));
        app.draw(&mut terminal).unwrap();
        app.handle_mouse(mouse(MouseEventKind::Drag(MouseButton::Left), end - 1, row));
        app.draw(&mut terminal).unwrap();
        app.handle_mouse(mouse(MouseEventKind::Up(MouseButton::Left), end - 1, row));
        match app.drain_intents().as_slice() {
            [AppIntent::CopyToClipboard(text)] => assert_eq!(text, "source"),
            other => panic!("expected only the clipboard intent, got {other:?}"),
        }
    }
}
