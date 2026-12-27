//! Session sidebar state, pointer gestures, and the shared session-list request.
//!
//! A picker open can join the in-flight query. Local mutations schedule a
//! follow-up refresh and invalidate its picker result. Connection loss discards
//! the entire old reply. Successful list snapshots belong to the gateway and
//! survive switches between sessions in the same connection.

use std::collections::{HashMap, HashSet};
use std::time::Duration;

use chrono::{Local, NaiveDate};
use ratatui::buffer::Buffer;
use ratatui::layout::{Position, Rect};
use tokio::time::Instant;
use wing_api_client::models::{SessionListDelta, SessionListRow, SessionListSnapshot};

use super::mouse::MouseOutcome;
use super::{App, AppIntent};
use crate::config::{SessionSidebarConfig, SidebarSide};
use crate::protocol::SessionStatus;
use crate::shared::pinning::local_activity_date;
use crate::shared::session_list::{SessionAge, SessionCandidate, session_forest};
use crate::shared::session_tree::Subs;
use crate::ui::session_sidebar::{self as ui, RowAction, SidebarContext, SidebarFrame, SidebarRow};
use crate::ui::toast::Toast;

// Leave enough space for a usable composer while reserving the sidebar.
const MIN_MAIN_WIDTH: u16 = 64;
const MIN_TERMINAL_WIDTH: u16 = MIN_MAIN_WIDTH + SessionSidebarConfig::MIN_WIDTH;
const MIN_HEIGHT: u16 = 8;
const WHEEL_SCROLL_SESSIONS: usize = 3;
fn split(area: Rect, open: bool, side: SidebarSide, preferred_width: u16) -> (Rect, Option<Rect>) {
    if !open || session_sidebar_too_small(area) {
        return (area, None);
    }
    let width = clamp_sidebar_width(i32::from(preferred_width), area.width);
    let mut main = Rect {
        width: area.width - width,
        ..area
    };
    let mut sidebar = Rect::new(area.x, area.y + 1, width, area.height - 1);
    match side {
        SidebarSide::Left => main.x += width,
        SidebarSide::Right => sidebar.x = main.right(),
    }
    (main, Some(sidebar))
}

fn clamp_sidebar_width(width: i32, screen_width: u16) -> u16 {
    let max_width = screen_width.saturating_sub(MIN_MAIN_WIDTH).clamp(
        SessionSidebarConfig::MIN_WIDTH,
        SessionSidebarConfig::MAX_WIDTH,
    );
    width.clamp(
        i32::from(SessionSidebarConfig::MIN_WIDTH),
        i32::from(max_width),
    ) as u16
}

struct SidebarResize {
    side: SidebarSide,
    start_column: u16,
    start_width: u16,
    preview_width: u16,
}

impl SidebarResize {
    fn width_at(&self, column: u16, screen_width: u16) -> u16 {
        let dx = i32::from(column) - i32::from(self.start_column);
        let change = match self.side {
            SidebarSide::Left => dx,
            SidebarSide::Right => -dx,
        };
        clamp_sidebar_width(i32::from(self.start_width) + change, screen_width)
    }
}

struct CurrentSession<'a> {
    id: &'a str,
    title: Option<&'a str>,
    workspace: Option<&'a str>,
    status: Option<SessionStatus>,
}

#[derive(Clone, Copy)]
struct TreeRow {
    index: usize,
    group: SessionAge,
    depth: usize,
    subs: Subs,
    folded: bool,
}

enum WatchPhase {
    Snapshot {
        deltas: Vec<SessionListDelta>,
        bytes: usize,
    },
    Live {
        seq: u64,
        pending: bool,
        rows: HashMap<String, SessionListRow>,
    },
    Retry(Instant),
}

const MAX_WATCH_DELTAS: usize = 128;
const MAX_WATCH_BYTES: usize = 16 * 1024 * 1024;

fn valid_list_row(row: &SessionListRow) -> bool {
    !row.info.id.is_empty() && row.sort_time.is_finite()
}

fn merge_watch_delta(
    rows: &mut HashMap<String, SessionListRow>,
    seq: &mut u64,
    delta: SessionListDelta,
) -> bool {
    if delta.seq == 0 {
        return false;
    }
    if delta.seq <= *seq {
        return true;
    }
    if Some(delta.seq) != seq.checked_add(1) {
        return false;
    }
    let mut ids = HashSet::new();
    if !delta
        .remove
        .iter()
        .all(|id| !id.is_empty() && ids.insert(id))
        || !delta
            .upsert
            .iter()
            .all(|row| valid_list_row(row) && ids.insert(&row.info.id))
    {
        return false;
    }
    for id in delta.remove {
        rows.remove(&id);
    }
    for row in delta.upsert {
        rows.insert(row.info.id.clone(), row);
    }
    *seq = delta.seq;
    true
}

#[derive(Default)]
pub(super) struct SessionSidebar {
    open: bool,
    pub frame: SidebarFrame,
    press: Option<(String, RowAction)>,
    resize: Option<SidebarResize>,
    // Live rows can be newer until a consumer calls flush_watch.
    snapshot: Option<Vec<SessionCandidate>>,
    consecutive_failures: u32,
    watch_generation: u64,
    watch_phase: Option<WatchPhase>,
    expanded: HashSet<String>,
    candidates: Vec<SessionCandidate>,
    rows: Vec<TreeRow>,
    current: Option<SessionCandidate>,
    current_was_synthetic: bool,
    group_day: Option<NaiveDate>,
    tree_dirty: bool,
    offset: usize,
}

impl SessionSidebar {
    pub fn new(open: bool) -> Self {
        Self {
            open,
            ..Self::default()
        }
    }

    pub fn layout(&self, area: Rect, config: SessionSidebarConfig) -> (Rect, Option<Rect>) {
        let width = self
            .resize
            .as_ref()
            .map_or(config.width, |drag| drag.preview_width);
        split(area, self.open, config.side, width)
    }

    pub fn is_resizing(&self) -> bool {
        self.resize.is_some()
    }

    pub fn cancel_resize(&mut self) {
        self.resize = None;
    }

    pub fn cancel_press(&mut self) {
        self.press = None;
    }

    pub fn connection_changed(&mut self, connected: bool) {
        self.cancel_press();
        if !connected {
            self.flush_watch();
            self.watch_phase = None;
        }
    }

    pub fn watch_deadline(&self, connected: bool) -> Option<Instant> {
        if !connected {
            return None;
        }
        match self.watch_phase {
            None => Some(Instant::now()),
            Some(WatchPhase::Retry(deadline)) => Some(deadline),
            _ => None,
        }
    }

    /// 连接上就只有一种动作：订阅（新代号）。行集只来自这条流。
    pub fn watch_action(&mut self, connected: bool) -> Option<u64> {
        if self.watch_deadline(connected)? > Instant::now() {
            return None;
        }
        self.watch_generation += 1;
        self.watch_phase = Some(WatchPhase::Snapshot {
            deltas: Vec::new(),
            bytes: 0,
        });
        Some(self.watch_generation)
    }

    pub fn reset_watch(&mut self, generation: Option<u64>) {
        if generation.is_some_and(|generation| generation != self.watch_generation)
            || matches!(self.watch_phase, None | Some(WatchPhase::Retry(_)))
        {
            return;
        }
        self.flush_watch();
        self.consecutive_failures = self.consecutive_failures.saturating_add(1);
        let delay = Duration::from_millis(250 * (1 << self.consecutive_failures.min(5)));
        self.watch_phase = Some(WatchPhase::Retry(Instant::now() + delay));
    }

    pub fn finish_watch(&mut self, generation: u64, result: Result<SessionListSnapshot, String>) {
        if generation != self.watch_generation
            || !matches!(self.watch_phase, Some(WatchPhase::Snapshot { .. }))
        {
            return;
        }
        let snapshot = match result {
            Ok(snapshot) if snapshot.generation == generation && snapshot.seq == 0 => snapshot,
            result => {
                tracing::warn!(error = ?result.err(), "session list synchronization failed");
                self.reset_watch(Some(generation));
                return;
            }
        };
        let mut rows = HashMap::new();
        for row in snapshot.sessions {
            if !valid_list_row(&row) || rows.insert(row.info.id.clone(), row).is_some() {
                self.reset_watch(Some(generation));
                return;
            }
        }
        let Some(WatchPhase::Snapshot { deltas, .. }) = &mut self.watch_phase else {
            unreachable!();
        };
        let mut seq = 0;
        if !std::mem::take(deltas)
            .into_iter()
            .all(|delta| merge_watch_delta(&mut rows, &mut seq, delta))
        {
            self.reset_watch(Some(generation));
            return;
        }
        self.watch_phase = Some(WatchPhase::Live {
            seq,
            rows,
            pending: true,
        });
        self.consecutive_failures = 0;
        // Publish the validated baseline immediately so it can also serve as the offline snapshot.
        self.flush_watch();
    }

    pub fn apply_watch_delta(&mut self, delta: SessionListDelta) {
        if delta.generation != self.watch_generation {
            return;
        }
        match &mut self.watch_phase {
            Some(WatchPhase::Snapshot { deltas, bytes }) => {
                let size =
                    serde_json::to_vec(&delta).map_or(MAX_WATCH_BYTES, |encoded| encoded.len());
                if deltas.len() == MAX_WATCH_DELTAS || *bytes + size > MAX_WATCH_BYTES {
                    self.reset_watch(None);
                } else {
                    *bytes += size;
                    deltas.push(delta);
                }
            }
            Some(WatchPhase::Live { seq, rows, pending }) => {
                let drops_expanded = delta.remove.iter().any(|id| self.expanded.contains(id));
                let previous = *seq;
                if !merge_watch_delta(rows, seq, delta) {
                    self.reset_watch(None);
                } else if *seq != previous {
                    *pending = true;
                    // Forget the expansion before the same ID can return in a later frame.
                    if drops_expanded {
                        self.flush_watch();
                    }
                }
            }
            _ => {}
        }
    }

    fn flush_watch(&mut self) {
        let Some(WatchPhase::Live { rows, pending, .. }) = &mut self.watch_phase else {
            return;
        };
        if !std::mem::take(pending) {
            return;
        }
        let mut rows: Vec<_> = rows.values().collect();
        rows.sort_unstable_by(|a, b| {
            (a.info.status == "inactive")
                .cmp(&(b.info.status == "inactive"))
                .then_with(|| b.sort_time.total_cmp(&a.sort_time))
                .then_with(|| a.info.id.cmp(&b.info.id))
        });
        let candidates = rows
            .into_iter()
            .map(|row| SessionCandidate::from(row.info.clone()))
            .collect();
        self.set_snapshot(candidates);
    }

    fn watching_live(&self) -> bool {
        matches!(self.watch_phase, Some(WatchPhase::Live { .. }))
    }

    /// 订阅是否**正在**失败重试（退避中）。还没产出首帧时，`/ss` 面板据此把占位
    /// 分成「加载中」与「更新失败」两种可见状态（见 `CandidateCache::sessions_sync_failed`）。
    ///
    /// 必须同时要求 `watch_phase.is_some()`：断连会清掉相位（`connection_changed`）但不清
    /// `consecutive_failures`，离线期间并没有重试在跑（`watch_deadline(false)` 为 None）——
    /// 只看计数会在离线时谎报「重试中」。离线态的精确信号由侧栏「离线」承载；占位离线时
    /// 回落「加载中…」是已知局限（两态设计）。
    pub fn watch_failing(&self) -> bool {
        self.consecutive_failures > 0 && self.watch_phase.is_some()
    }

    fn set_snapshot(&mut self, candidates: Vec<SessionCandidate>) {
        if self.snapshot.as_ref() != Some(&candidates) {
            if !self.expanded.is_empty() {
                let ids: HashSet<_> = candidates.iter().map(|row| row.id.as_str()).collect();
                self.expanded.retain(|id| ids.contains(id.as_str()));
            }
            self.snapshot = Some(candidates);
            self.tree_dirty = true;
        }
    }

    fn sync_current(&mut self, current: Option<CurrentSession<'_>>, area: Rect, today: NaiveDate) {
        self.flush_watch();
        let Some(current) = current else {
            if self.current.take().is_some() || self.tree_dirty || self.group_day != Some(today) {
                self.rebuild(area, today, None);
                self.tree_dirty = false;
                self.group_day = Some(today);
            }
            self.clamp_offset(area);
            return;
        };
        let reveal = self.current.as_ref().is_none_or(|row| row.id != current.id);
        if self.current.as_ref().is_none_or(|row| {
            row.id != current.id
                || row.parsed_status() != current.status
                || row.title != current.title.unwrap_or_default()
                || row.workspace != current.workspace.unwrap_or_default()
        }) {
            self.current = Some(SessionCandidate {
                id: current.id.to_owned(),
                parent: None,
                title: current.title.unwrap_or_default().to_owned(),
                workspace: current.workspace.unwrap_or_default().to_owned(),
                status: current
                    .status
                    .map_or_else(String::new, |status| status.as_str().to_owned()),
                last_interaction: String::new(),
                pinned: false,
                pin_added_at: None,
            });
            self.tree_dirty = true;
        }
        if self.tree_dirty || self.group_day != Some(today) {
            self.rebuild(area, today, reveal.then_some(current.id));
            self.tree_dirty = false;
            self.group_day = Some(today);
        }
        self.clamp_offset(area);
    }

    fn rebuild(&mut self, area: Rect, today: NaiveDate, reveal: Option<&str>) {
        let anchor = self
            .rows
            .get(self.offset)
            .map(|row| self.candidates[row.index].id.clone());
        if let Some(snapshot) = &self.snapshot {
            self.candidates.clone_from(snapshot);
        } else {
            self.candidates.clear();
        }
        let mut reveal = reveal;
        let mut synthetic = None;
        if let Some(current) = &self.current {
            if let Some(row) = self.candidates.iter_mut().find(|row| row.id == current.id) {
                if self.current_was_synthetic {
                    reveal = Some(&current.id);
                }
                // An interactive ask can be visible in the list before its panel arrives.
                // Keep the more specific state while the local turn is still in flight.
                match (current.parsed_status(), row.parsed_status()) {
                    (None, _) | (Some(SessionStatus::Working), Some(SessionStatus::Waiting)) => {}
                    (Some(_), _) => row.status.clone_from(&current.status),
                }
            } else {
                synthetic = Some(self.candidates.len());
                self.candidates.push(current.clone());
            }
        }
        self.current_was_synthetic = synthetic.is_some();
        let forest = session_forest(&self.candidates);
        if let Some(index) =
            reveal.and_then(|id| self.candidates.iter().position(|row| row.id == id))
        {
            for ancestor in forest.ancestors(index) {
                self.expanded.insert(self.candidates[ancestor].id.clone());
            }
        }

        self.rows.clear();
        let mut remaining = forest.tree();
        while let Some(root) = remaining.first() {
            // Sub counts include every descendant, so the preorder slice contains the whole tree.
            let (tree, rest) = remaining.split_at(forest.subs(root.index).descendants + 1);
            remaining = rest;
            let date = if synthetic == Some(root.index) {
                Some(today)
            } else {
                forest.activity_of(root.index).and_then(|source| {
                    local_activity_date(&self.candidates[source].last_interaction)
                })
            };
            let group = SessionAge::of(date, today);
            let mut folded_depth = None;
            for entry in tree {
                if folded_depth.is_some_and(|depth| entry.depth > depth) {
                    continue;
                }
                let subs = forest.subs(entry.index);
                let folded = subs.descendants > 0
                    && !self.expanded.contains(&self.candidates[entry.index].id);
                folded_depth = folded.then_some(entry.depth);
                self.rows.push(TreeRow {
                    index: entry.index,
                    depth: entry.depth,
                    subs,
                    group,
                    folded,
                });
            }
        }
        self.rows.sort_by_key(|row| row.group);

        if let Some(index) = anchor.as_deref().and_then(|id| self.row_position(id)) {
            self.offset = index;
        }
        if let Some(index) = reveal.and_then(|id| self.row_position(id)) {
            let fitting =
                ui::fitting_rows(area, self.rows[..=index].iter().rev().map(|row| row.group));
            let earliest = (index + 1).saturating_sub(fitting).min(index);
            self.offset = self.offset.clamp(earliest, index);
        }
    }

    fn row_position(&self, id: &str) -> Option<usize> {
        self.rows
            .iter()
            .position(|row| self.candidates[row.index].id == id)
    }

    fn clamp_offset(&mut self, area: Rect) {
        let final_page = ui::fitting_rows(area, self.rows.iter().rev().map(|row| row.group));
        self.offset = self.offset.min(self.rows.len().saturating_sub(final_page));
    }

    fn toggle_children(&mut self, id: String) {
        self.flush_watch();
        if !self.expanded.remove(&id) {
            self.expanded.insert(id);
        }
        self.tree_dirty = true;
    }

    pub fn scroll(&mut self, down: bool) -> MouseOutcome {
        let previous = self.offset;
        let area = self.frame.area;
        let (before, after) = self.rows.split_at(previous);
        self.offset = if down {
            let page = after.iter().take(WHEEL_SCROLL_SESSIONS);
            previous + ui::fitting_rows(area, page.map(|row| row.group))
        } else {
            // Counting groups in reverse preserves the height of the preceding page.
            let page = before.iter().rev().take(WHEEL_SCROLL_SESSIONS);
            previous - ui::fitting_rows(area, page.map(|row| row.group))
        };
        self.clamp_offset(area);
        if previous != self.offset {
            MouseOutcome::Immediate
        } else {
            MouseOutcome::Ignored
        }
    }
}

impl App {
    pub(super) fn toggle_session_sidebar(&mut self) {
        self.session_sidebar.open = !self.session_sidebar.open;
        self.session_sidebar.cancel_press();
        self.session_sidebar.cancel_resize();
        if !self.session_sidebar.open {
            self.session_sidebar.frame = SidebarFrame::default();
        }
        if !session_sidebar_too_small(self.geometry.area()) {
            // Inline terminal graphics may still cover cells reassigned to the side column.
            self.needs_full_redraw |= self.images.is_enabled();
        } else if self.session_sidebar.open {
            self.show_toast(Toast::info(
                format!("会话侧栏需要 {MIN_TERMINAL_WIDTH} 列 × {MIN_HEIGHT} 行"),
                Duration::from_secs(3),
            ));
        }
    }

    pub(super) fn draw_session_sidebar(
        &mut self,
        area: Option<Rect>,
        side: SidebarSide,
        buf: &mut Buffer,
    ) {
        let session_id = self.view.session_id();
        let sidebar = &mut self.session_sidebar;
        if sidebar.frame.area != area.unwrap_or_default() {
            sidebar.cancel_press();
        }
        let Some(area) = area else {
            sidebar.frame = SidebarFrame::default();
            return;
        };
        let status = if self
            .pending_session_snapshot
            .as_ref()
            .is_some_and(|pending| Some(pending.session_id.as_str()) == session_id)
        {
            None
        } else if !self.ask_panels.is_empty() {
            Some(SessionStatus::Waiting)
        } else if self.turn.working {
            Some(SessionStatus::Working)
        } else {
            Some(SessionStatus::Idle)
        };
        sidebar.sync_current(
            session_id.map(|id| CurrentSession {
                id,
                title: self
                    .status
                    .session_name
                    .as_deref()
                    .filter(|title| !title.is_empty()),
                workspace: self.status.workdir.as_deref(),
                status,
            }),
            area,
            Local::now().date_naive(),
        );
        let capacity = ui::fitting_rows(
            area,
            sidebar
                .rows
                .iter()
                .skip(sidebar.offset)
                .map(|row| row.group),
        );
        let total = sidebar.rows.len();
        let range = (total > capacity && capacity > 0).then(|| {
            let first = sidebar.offset + 1;
            let last = (sidebar.offset + capacity).min(total);
            format!("{first}–{last}/{total}")
        });
        let message = if !self.connected {
            Some("离线")
        } else if sidebar.consecutive_failures > 0 {
            // 「曾失败」状态指示（离线已在上面先判）：与 `watch_failing()` 的「正在重试」
            // 刻意不同——后者额外要求相位在途，供 /ss 占位用；侧栏这里只要上次失败过就提示。
            Some("更新失败")
        } else if sidebar.snapshot.is_none()
            || matches!(sidebar.watch_phase, Some(WatchPhase::Snapshot { .. }))
        {
            Some("加载中…")
        } else {
            range.as_deref()
        };
        sidebar.frame = ui::render(
            area,
            buf,
            SidebarContext {
                side,
                resizing: sidebar.is_resizing(),
                palette: &self.palette,
                current_id: session_id.unwrap_or_default(),
                message,
            },
            sidebar.rows.iter().skip(sidebar.offset).map(|row| {
                let candidate = &sidebar.candidates[row.index];
                SidebarRow {
                    candidate,
                    group: row.group,
                    depth: row.depth,
                    subs: row.subs,
                    collapsed: row.folded,
                }
            }),
        );
    }

    pub(super) fn sidebar_press(&mut self, position: Position) -> MouseOutcome {
        self.cancel_selection();
        let sidebar = &mut self.session_sidebar;
        if sidebar.frame.divider.contains(position) {
            sidebar.resize = Some(SidebarResize {
                side: self.config.layout.session_sidebar.side,
                start_column: position.x,
                start_width: sidebar.frame.area.width,
                preview_width: sidebar.frame.area.width,
            });
            self.needs_full_redraw |= self.images.is_enabled();
            return MouseOutcome::Immediate;
        }
        sidebar.press = sidebar
            .frame
            .hit(position)
            .map(|(id, action)| (id.to_owned(), action));
        MouseOutcome::Immediate
    }

    pub(super) fn resize_sidebar_to(&mut self, column: u16) -> Option<MouseOutcome> {
        let drag = self.session_sidebar.resize.as_mut()?;
        let width = drag.width_at(column, self.geometry.width());
        if width == drag.preview_width {
            return Some(MouseOutcome::Ignored);
        }
        drag.preview_width = width;
        Some(MouseOutcome::Coalesced)
    }

    pub(super) fn sidebar_release(&mut self, position: Position) -> Option<MouseOutcome> {
        if let Some(drag) = self.session_sidebar.resize.take() {
            if !self.background_pointer_blocked() {
                let width = drag.width_at(position.x, self.geometry.width());
                if width != drag.start_width {
                    self.config.layout.session_sidebar.width = width;
                    if let Some(snapshot) = &mut self.config_snapshot {
                        snapshot.layout.session_sidebar.width = width;
                    }
                    self.push_intent(AppIntent::SaveSidebarWidth { width });
                }
            }
            return Some(MouseOutcome::Immediate);
        }
        let (id, action) = self.session_sidebar.press.take()?;
        if self.background_pointer_blocked()
            || self.session_sidebar.frame.hit(position) != Some((id.as_str(), action))
        {
            return Some(MouseOutcome::Ignored);
        }
        match action {
            RowAction::ToggleChildren => self.session_sidebar.toggle_children(id),
            RowAction::Open
                if Some(id.as_str()) != self.session_id() && self.user_input_ready() =>
            {
                self.push_intent(AppIntent::ResumeSession { session_id: id });
            }
            RowAction::Open => return Some(MouseOutcome::Ignored),
        }
        Some(MouseOutcome::Immediate)
    }

    pub(super) fn finish_sidebar_width_save(
        &mut self,
        result: Result<(), crate::config::store::StoreError>,
    ) {
        if let Err(error) = result {
            self.show_toast(Toast::warning(
                format!("侧栏宽度保存失败：{error}"),
                Duration::from_secs(4),
            ));
        }
    }

    pub(super) fn apply_watched_session_picker(&mut self) -> bool {
        if !self.session_sidebar.watching_live() {
            return false;
        }
        self.session_sidebar.flush_watch();
        let candidates = self.session_sidebar.snapshot.clone().unwrap_or_default();
        self.apply_popup_sessions(&candidates);
        true
    }

    /// 会话面板还**没有行集**（`sessions_fetched` 为假）时把它补到最新事实：
    /// 订阅仍 `Live`（行集被 `/rename` / `/workdir` 回执失效，相位没动）就**先填行**，
    /// 填不上（订阅未 live）才画同步状态占位（加载中 / 更新失败 / 离线）。
    /// 已有行集的面板不动，避免光标跳动。回执路径与非回执路径
    /// （`SessionListChanged` / `SessionListReset` 触发的 reset_watch）共用这一处。
    pub(super) fn refresh_waiting_session_placeholder(&mut self) {
        if self.popup.active.session_panel_command().is_none() || self.popup.cache.sessions_fetched
        {
            return;
        }
        if self.apply_watched_session_picker() {
            return;
        }
        self.update_popup();
    }
}

fn session_sidebar_too_small(area: Rect) -> bool {
    area.width < MIN_TERMINAL_WIDTH || area.height < MIN_HEIGHT
}

#[cfg(test)]
mod tests {
    use super::*;

    fn watch_row(id: &str, sort_time: f64) -> SessionListRow {
        SessionListRow {
            info: serde_json::from_value(serde_json::json!({"id": id, "status": "idle"})).unwrap(),
            sort_time,
        }
    }

    fn delta(seq: u64, upsert: Vec<SessionListRow>, remove: Vec<String>) -> SessionListDelta {
        SessionListDelta {
            generation: 1,
            seq,
            upsert,
            remove,
            archive_changed: None,
        }
    }

    fn finish_baseline(
        sidebar: &mut SessionSidebar,
        generation: u64,
        sessions: Vec<SessionListRow>,
    ) {
        sidebar.finish_watch(
            generation,
            Ok(SessionListSnapshot {
                generation,
                seq: 0,
                sessions,
            }),
        );
    }

    fn live_sidebar() -> SessionSidebar {
        let mut sidebar = SessionSidebar::new(false);
        assert_eq!(sidebar.watch_action(true), Some(1));
        finish_baseline(
            &mut sidebar,
            1,
            vec![watch_row("first", 1.0), watch_row("second", 0.0)],
        );
        sidebar
    }

    fn snapshot_ids(sidebar: &SessionSidebar) -> Vec<&str> {
        sidebar
            .snapshot
            .as_ref()
            .unwrap()
            .iter()
            .map(|row| row.id.as_str())
            .collect()
    }

    #[test]
    fn unread_frames_advance_the_sequence_until_the_first_sidebar_read() {
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

        let mut app = App::new("current".into(), crate::config::AppConfig::default(), None);
        let mut sidebar = live_sidebar();
        for seq in 1..=25 {
            sidebar.apply_watch_delta(delta(
                seq,
                vec![watch_row("second", seq as f64 + 1.0)],
                vec![],
            ));
        }
        sidebar.apply_watch_delta(delta(24, vec![watch_row("stale", 100.0)], vec![]));
        app.session_sidebar = sidebar;
        app.handle_key(KeyEvent::new(KeyCode::Char('h'), KeyModifiers::NONE));
        assert_eq!(app.input.text(), "h");
        assert!(!app.popup.cache.sessions_fetched);

        let sidebar = &mut app.session_sidebar;
        assert!(matches!(
            sidebar.watch_phase,
            Some(WatchPhase::Live {
                seq: 25,
                pending: true,
                ..
            })
        ));
        assert_eq!(snapshot_ids(sidebar), ["first", "second"]);

        let area = Rect::new(0, 1, 24, 12);
        let today = NaiveDate::from_ymd_opt(2026, 12, 31).unwrap();
        sidebar.sync_current(None, area, today);
        assert_eq!(snapshot_ids(sidebar), ["second", "first"]);
        let Some(WatchPhase::Live { pending, rows, .. }) = &mut sidebar.watch_phase else {
            panic!("the watch should still be live");
        };
        assert!(!*pending);
        // A sentinel makes a second materialization observable even when set_snapshot deduplicates.
        rows.insert("sentinel".into(), watch_row("sentinel", 100.0));
        sidebar.sync_current(None, area, today);
        assert_eq!(snapshot_ids(sidebar), ["second", "first"]);

        app.input.set_text("/ss");
        app.update_popup_from_input();
        assert!(app.popup.cache.sessions_fetched);
        assert_eq!(app.popup.cache.sessions.len(), 2);
    }

    #[test]
    fn losing_the_watch_retains_the_last_valid_rows() {
        for stop in ["disconnect", "reset", "gap", "invalid frame"] {
            let mut sidebar = live_sidebar();
            sidebar.apply_watch_delta(delta(
                1,
                vec![watch_row("latest", 10.0)],
                vec!["first".into()],
            ));
            assert_eq!(snapshot_ids(&sidebar), ["first", "second"]);
            match stop {
                "disconnect" => sidebar.connection_changed(false),
                "reset" => sidebar.reset_watch(Some(1)),
                "gap" => sidebar.apply_watch_delta(delta(
                    3,
                    vec![watch_row("skipped", 20.0)],
                    vec!["latest".into()],
                )),
                "invalid frame" => sidebar.apply_watch_delta(delta(
                    2,
                    vec![watch_row("latest", 20.0)],
                    vec!["latest".into()],
                )),
                _ => unreachable!(),
            }
            assert!(!sidebar.watching_live(), "{stop}");
            assert_eq!(sidebar.watch_failing(), stop != "disconnect", "{stop}");
            assert_eq!(snapshot_ids(&sidebar), ["latest", "second"], "{stop}");
        }
    }

    #[test]
    fn replay_failure_preserves_the_entire_previous_baseline() {
        let mut sidebar = live_sidebar();
        sidebar.connection_changed(false);
        assert_eq!(sidebar.watch_action(true), Some(2));
        for seq in [1, 3] {
            sidebar.apply_watch_delta(SessionListDelta {
                generation: 2,
                ..delta(seq, vec![watch_row("partial", 20.0)], vec![])
            });
        }
        finish_baseline(&mut sidebar, 2, vec![watch_row("next", 10.0)]);
        assert!(sidebar.watch_failing());
        assert_eq!(snapshot_ids(&sidebar), ["first", "second"]);
    }

    #[test]
    fn an_expanded_id_stays_folded_after_removal_and_reinsertion_between_draws() {
        let mut sidebar = live_sidebar();
        let parent = watch_row("parent", 3.0);
        let mut child = watch_row("child", 2.0);
        child.info.parent_session_id = Some("parent".into());
        sidebar.apply_watch_delta(delta(1, vec![parent.clone(), child], vec![]));
        sidebar.toggle_children("parent".into());
        assert!(sidebar.expanded.contains("parent"));
        assert_eq!(
            snapshot_ids(&sidebar),
            ["parent", "child", "first", "second"]
        );

        sidebar.apply_watch_delta(delta(2, vec![watch_row("first", 10.0)], vec![]));
        sidebar.apply_watch_delta(delta(1, vec![], vec!["parent".into()]));
        assert!(sidebar.expanded.contains("parent"));
        assert_eq!(snapshot_ids(&sidebar)[0], "parent");

        sidebar.apply_watch_delta(delta(3, vec![], vec!["parent".into()]));
        assert!(!sidebar.expanded.contains("parent"));
        assert_eq!(snapshot_ids(&sidebar), ["first", "child", "second"]);
        sidebar.apply_watch_delta(delta(4, vec![parent], vec![]));
        sidebar.sync_current(
            None,
            Rect::new(0, 1, 24, 12),
            NaiveDate::from_ymd_opt(2026, 12, 31).unwrap(),
        );
        assert!(sidebar.rows[sidebar.row_position("parent").unwrap()].folded);
        assert!(sidebar.row_position("child").is_none());
    }

    #[test]
    fn a_new_calendar_day_regroups_an_unchanged_snapshot() {
        let area = Rect::new(0, 1, 24, 12);
        let mut sidebar = SessionSidebar::new(true);
        let today = NaiveDate::from_ymd_opt(2026, 12, 31).unwrap();
        sidebar.set_snapshot(vec![SessionCandidate {
            id: "current".into(),
            parent: None,
            title: "Current".into(),
            workspace: String::new(),
            status: "idle".into(),
            last_interaction: "2026-12-31T23:55:00".into(),
            pinned: false,
            pin_added_at: None,
        }]);
        let current = || CurrentSession {
            id: "current",
            title: Some("Current"),
            workspace: None,
            status: Some(SessionStatus::Idle),
        };
        sidebar.sync_current(Some(current()), area, today);
        assert_eq!(sidebar.rows[0].group, SessionAge::Recent);
        assert!(!sidebar.tree_dirty);
        sidebar.sync_current(Some(current()), area, today.succ_opt().unwrap());
        assert_eq!(sidebar.rows[0].group, SessionAge::Yesterday);
    }
}
