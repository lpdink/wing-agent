//! PopupState — aggregated popup state and candidate cache.

use wing_api_client::models::{BranchTargetInfo, BranchesResponse};

use crate::ui::cells::tool_call::truncate_by_chars;
use crate::ui::popup::ActivePopup;
use crate::ui::popup::command::CandidateCache;
use crate::ui::popup::command::PopupAction;
use crate::ui::popup::command::SessionQuery;

pub(super) const BRANCH_OFFLINE: &str =
    "Branch targets unavailable offline — Esc and reopen after reconnecting";
pub(super) const BRANCH_SYNCING: &str = "Waiting for session history — Esc and reopen when ready";
pub(super) const BRANCH_NO_SESSION: &str = "Send a message to start a session";
pub(super) const BRANCH_RESELECT: &str =
    "Branch selection expired — reopen the picker and select again";

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum BranchCommand {
    Fork,
    Rewind,
}

impl BranchCommand {
    pub fn parse(command: &str) -> Option<Self> {
        match command {
            "/fork" => Some(Self::Fork),
            "/rewind" => Some(Self::Rewind),
            _ => None,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Fork => "/fork",
            Self::Rewind => "/rewind",
        }
    }
}

/// A confirmed row remains valid after closing the popup, until the session changes or resyncs.
#[derive(Debug)]
pub struct BranchSelection {
    pub(super) session_id: String,
    pub(super) open_id: u64,
    pub(super) target_uuid: String,
    generation: u64,
}

struct BranchPopup {
    command: BranchCommand,
    session_id: Option<String>,
    open_id: u64,
    load: BranchLoad,
}

enum BranchLoad {
    Loading,
    Blocked(&'static str),
    Failed(String),
    Ready(Vec<(String, String)>),
}

impl BranchLoad {
    fn display(&self) -> Result<&[(String, String)], &str> {
        match self {
            Self::Loading => Err("Loading branch targets…"),
            Self::Blocked(status) => Err(status),
            Self::Failed(status) => Err(status),
            Self::Ready(rows) => Ok(rows),
        }
    }
}

/// Aggregated popup state: active popup and candidate cache.
#[derive(Default)]
pub struct PopupState {
    /// Current popup state (None when inactive).
    pub active: ActivePopup,
    /// Cached sub-command candidates.
    pub cache: CandidateCache,
    /// 会话面板的层视图状态（从根层逐层进入的路径）。
    pub level_view: LevelView,
    branch: Option<BranchPopup>,
    branch_open_id: u64,
    branch_generation: u64,
}

impl PopupState {
    /// Update popup state based on input text.
    ///
    /// Returns the popup action if a candidate fetch is needed.
    pub fn update_from_input(&mut self, text: &str, current: &str) -> Option<PopupAction> {
        self.branch = None;
        let query = self.level_view.query(current);
        let action = self.active.update_from_input(text, &self.cache, query);
        // 面板不在会话子命令态（关掉了 / 换了个命令）→ 层状态归零：
        // `scope` 不跨面板记忆。搜索态与等待首帧的占位都仍算会话子命令态，
        // 所以清掉过滤词 / 订阅恢复能回到原来那一层。
        if self.active.session_panel_command().is_none() {
            self.level_view.reset();
        }
        action
    }

    pub(super) fn update_branches(
        &mut self,
        command: BranchCommand,
        args: &str,
        from_input: bool,
        session: Result<String, &'static str>,
    ) -> Option<(String, u64)> {
        let mut request = None;
        if self
            .branch
            .as_ref()
            .is_none_or(|popup| popup.command != command)
        {
            if !from_input {
                self.close_active();
                return None;
            }
            self.level_view.reset();
            self.branch_open_id = self.branch_open_id.wrapping_add(1);
            let open_id = self.branch_open_id;
            let (session_id, load) = match session {
                Ok(id) => {
                    request = Some((id.clone(), open_id));
                    (Some(id), BranchLoad::Loading)
                }
                Err(status) => (None, BranchLoad::Blocked(status)),
            };
            self.branch = Some(BranchPopup {
                command,
                session_id,
                open_id,
                load,
            });
        }
        if let Some(popup) = &self.branch {
            let selected = match &self.active {
                ActivePopup::SubCommand {
                    command: name,
                    filter,
                    ..
                } if !from_input && name == command.name() && filter == args => {
                    self.active.selected_name().map(str::to_owned)
                }
                _ => None,
            };
            self.active
                .show_branch_candidates(command.name(), args, popup.load.display());
            if let Some(selected) = selected {
                self.active.reselect(&selected);
            }
        }
        request
    }

    pub(super) fn branch_is_loading(&self, session_id: &str, open_id: u64) -> bool {
        self.branch.as_ref().is_some_and(|popup| {
            popup.session_id.as_deref() == Some(session_id)
                && popup.open_id == open_id
                && matches!(popup.load, BranchLoad::Loading)
        })
    }

    pub(super) fn finish_branch_fetch(
        &mut self,
        session_id: &str,
        open_id: u64,
        result: Result<BranchesResponse, String>,
    ) -> bool {
        if !self.branch_is_loading(session_id, open_id) {
            return false;
        }
        let popup = self.branch.as_mut().expect("matching branch popup");
        popup.load = match result {
            Ok(response) => branch_rows(response.targets),
            Err(error) => {
                let detail = truncate_by_chars(error.lines().next().unwrap_or_default(), 64);
                BranchLoad::Failed(format!(
                    "Branch targets failed — Esc and reopen to retry ({detail})"
                ))
            }
        };
        true
    }

    pub(super) fn apply_branch_targets(
        &mut self,
        session_id: &str,
        targets: Vec<BranchTargetInfo>,
    ) -> bool {
        let Some(popup) = self.branch.as_mut().filter(|popup| {
            popup.session_id.as_deref() == Some(session_id)
                && !matches!(popup.load, BranchLoad::Blocked(_))
        }) else {
            return false;
        };
        popup.load = branch_rows(targets);
        true
    }

    pub(super) fn select_branch(
        &self,
        command: BranchCommand,
        session_id: &str,
        target_uuid: &str,
    ) -> Option<BranchSelection> {
        let popup = self.branch.as_ref()?;
        if popup.command != command || popup.session_id.as_deref() != Some(session_id) {
            return None;
        }
        let BranchLoad::Ready(rows) = &popup.load else {
            return None;
        };
        if target_uuid.is_empty() || !rows.iter().any(|(uuid, _)| uuid == target_uuid) {
            return None;
        }
        Some(BranchSelection {
            session_id: session_id.to_owned(),
            open_id: popup.open_id,
            target_uuid: target_uuid.to_owned(),
            generation: self.branch_generation,
        })
    }

    pub(super) fn branch_selection_is_current(&self, selection: &BranchSelection) -> bool {
        selection.generation == self.branch_generation
    }

    pub(super) fn branch_status(&self) -> Option<&str> {
        self.branch.as_ref()?.load.display().err()
    }

    pub(super) fn invalidate_branch_session(&mut self, status: &'static str) -> bool {
        self.branch_generation = self.branch_generation.wrapping_add(1);
        if let Some(popup) = &mut self.branch {
            popup.load = BranchLoad::Blocked(status);
            return true;
        }
        false
    }

    /// Reset all popup state (e.g., on session switch).
    pub fn reset(&mut self) {
        self.cache.clear();
        self.close_active();
    }

    /// 关掉当前 popup —— 唯一的关闭口：层的状态随面板一起结束。
    pub fn close_active(&mut self) {
        self.active = ActivePopup::None;
        self.branch = None;
        self.level_view.reset();
    }

    /// Get the popup height (0 if no popup).
    pub fn height(&self) -> u16 {
        self.active.height()
    }
}

fn branch_rows(targets: Vec<BranchTargetInfo>) -> BranchLoad {
    BranchLoad::Ready(
        targets
            .into_iter()
            .map(|target| {
                let preview = truncate_by_chars(&target.content, 80);
                (target.uuid, preview)
            })
            .collect(),
    )
}

/// 会话面板的层视图状态：从根层逐层进入的**路径**。
///
/// 住在 App（[`PopupState`]）而不是 `ActivePopup`：popup 每次按键都整体重建，状态得
/// 活得更久（一个面板生命周期内保持，关闭即归零）。
///
/// 用路径而不是单个 `scope`：`←` 要回到父层、退回时光标要落回「你刚才进来的那一行」，
/// 而「父是谁」只有森林知道——路径的 `last()` 就是当前层，`pop()` 一步退一层，两者都
/// 不需要再问拓扑。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LevelView {
    path: Vec<String>,
}

impl LevelView {
    /// 当前层（`None` = 根层 = 任务层）。给 [`Self::query`] 用：层的 `scope` 只喂投影；
    /// 「在第几层」归 [`Self::depth`]（键位路由与 Esc 阶梯读它）。
    fn scope(&self) -> Option<&str> {
        self.path.last().map(String::as_str)
    }

    /// 层数（0 = 根层）。
    pub fn depth(&self) -> usize {
        self.path.len()
    }

    /// 进入 `id` 的子会话（下一层）。
    pub fn enter(&mut self, id: &str) {
        self.path.push(id.to_string());
    }

    /// 退回上一层，返回刚离开的那一层（根层返回 `None`，路径不动）。
    pub fn back(&mut self) -> Option<String> {
        self.path.pop()
    }

    /// 回到根层（面板关闭 / 路径上某一层消失）。
    pub fn reset(&mut self) {
        self.path.clear();
    }

    /// payload 变了：路径上任一层不在新列表里（归档 / 删除）→ 整条路径清空回根层。
    ///
    /// 为什么是整条而不是截断到还能走通的那一段：更深层的入口都得从根一层层进去，
    /// 中间断掉就等于没有入口。
    pub fn retain_existing(&mut self, mut exists: impl FnMut(&str) -> bool) {
        if !self.path.iter().all(|id| exists(id)) {
            self.reset();
        }
    }

    /// 投影参数（当前会话由 App 给：它的祖先链在层视图里点亮）。
    pub fn query<'a>(&'a self, current: &'a str) -> SessionQuery<'a> {
        SessionQuery {
            scope: self.scope(),
            current: Some(current),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn entering_and_going_back_walks_one_level_at_a_time() {
        let mut view = LevelView::default();
        assert_eq!(view.scope(), None);
        assert_eq!(view.depth(), 0);

        view.enter("A");
        view.enter("B");
        assert_eq!((view.scope(), view.depth()), (Some("B"), 2));
        // 退回：返回的是刚离开的那一层（调用方据此把光标放回那一行）。
        assert_eq!(view.back().as_deref(), Some("B"));
        assert_eq!(view.scope(), Some("A"));
        assert_eq!(view.back().as_deref(), Some("A"));
        assert_eq!(view.scope(), None);
        // 根层再退 = no-op。
        assert_eq!(view.back(), None);
        assert_eq!(view.depth(), 0);
    }

    #[test]
    fn a_vanished_ancestor_sends_the_whole_path_back_to_the_root() {
        let mut view = LevelView::default();
        view.enter("A");
        view.enter("B");

        // 路径完整：不动。
        view.retain_existing(|id| ["A", "B"].contains(&id));
        assert_eq!(view.depth(), 2);

        // 中间那一层没了：整条路径作废（更深层的入口都得从根走）。
        view.retain_existing(|id| id == "B");
        assert_eq!(view.depth(), 0);
        assert_eq!(view.scope(), None);
    }

    #[test]
    fn the_query_carries_the_scope_and_the_current_session() {
        let mut view = LevelView::default();
        let query = view.query("me");
        assert_eq!(query.scope, None);
        assert_eq!(query.current, Some("me"));

        view.enter("A");
        assert_eq!(view.query("me").scope, Some("A"));
    }
}
