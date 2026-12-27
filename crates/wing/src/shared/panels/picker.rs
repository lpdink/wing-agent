//! ModelPanel — the `/model` adapter on the selection-panel kernel.
//!
//! Provider tabs (pages) × model rows:
//! - `←`/`→` switch provider (clamped at the ends — no wrap-around),
//! - `↑`/`↓` move the model cursor (clamped at the ends; per-provider memory),
//! - `Enter` applies the highlighted model's **id** in one keypress —
//!   there is no confirm page (model switching is a cheap, reversible act),
//! - `Esc` cancels (the app closes the panel; no request is sent),
//! - provider tabs and model rows are windowed by the kernel (≤ 5 visible),
//!   the cursor / active tab stays centered while scrolling, and the window is
//!   pinned at the ends. How a window is drawn is the render layer's business:
//!   model rows carry no overflow glyphs (they stay column-aligned), while a
//!   tab strip that scrolls gets `‹` / `›` at its edges.
//!
//! Opening preselects the session's current model **by id**: the cursor lands
//! on that row (its provider page becomes active) and a `●` mark (the kernel's
//! committed row) identifies the model currently in use. An unknown id (or a
//! session that has none — old metadata without a reference word) falls back to
//! the first page / first row without a mark.
//!
//! Identity is the **model id** (`providers[].models[].id`, globally unique):
//! `Enter` produces exactly the id the gateway's `session/update` takes —
//! no name-based re-resolution, so same-named models across providers cannot
//! be confused (they carry different ids), and the provider is only the tab
//! grouping / display dimension.

use std::collections::HashMap;

use crossterm::event::KeyCode;
use crossterm::event::KeyEvent;

use wing_api_client::models::ModelDetail;
use wing_api_client::models::ProviderModels;

use super::PageKind;
use super::SelectionPanel;

/// Outcome of a key event for the app to act on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ModelPanelAction {
    /// Key consumed, nothing to do.
    None,
    /// Enter on a model row: apply this model id.
    Apply { model_id: String },
    /// Esc: close the panel without changing anything.
    Cancel,
}

/// Interactive state of the model picker.
#[derive(Debug, Clone)]
pub struct ModelPanel {
    /// Provider groups + their declared models (from the last successful fetch).
    sources: Vec<ProviderModels>,
    /// Active provider page.
    current: usize,
    /// Per-provider model cursor.
    cursors: Vec<usize>,
    /// Per-provider committed row: the session's active model (`●` mark).
    committed: Vec<Option<usize>>,
}

impl ModelPanel {
    /// Build a panel from fetched sources, preselecting the session's active
    /// model id when known.
    pub fn new(sources: Vec<ProviderModels>, current_model_id: Option<&str>) -> Self {
        let mut panel = Self {
            cursors: vec![0; sources.len()],
            committed: vec![None; sources.len()],
            current: 0,
            sources,
        };
        panel.preselect(current_model_id);
        panel
    }

    /// Refresh by model id, following the active cursor and current mark across providers.
    /// Other cursors stay with their provider. An empty update leaves the last good catalog visible.
    pub fn set_sources(&mut self, sources: Vec<ProviderModels>) {
        if sources.is_empty() {
            return;
        }
        let active_id = self.model_at(self.cursor()).map(|model| model.id.as_str());
        let marked_id = self.sources.iter().enumerate().find_map(|(page, group)| {
            let model = group.models.get(self.committed_at(page)?)?;
            Some(model.id.as_str())
        });
        let remembered: HashMap<_, _> = self
            .sources
            .iter()
            .enumerate()
            .filter_map(|(page, group)| {
                let model = group.models.get(self.cursor_at(page))?;
                Some((group.provider.as_str(), model.id.as_str()))
            })
            .collect();
        let mut cursors: Vec<_> = sources
            .iter()
            .map(|group| {
                remembered
                    .get(group.provider.as_str())
                    .and_then(|id| group.models.iter().position(|model| model.id == *id))
                    .unwrap_or(0)
            })
            .collect();
        let mut committed = vec![None; sources.len()];
        if let Some((page, row)) = marked_id.and_then(|id| Self::find_model(&sources, id)) {
            committed[page] = Some(row);
        }
        let current =
            if let Some((page, row)) = active_id.and_then(|id| Self::find_model(&sources, id)) {
                cursors[page] = row;
                page
            } else {
                sources
                    .iter()
                    .position(|group| group.provider == self.provider())
                    .unwrap_or(0)
            };

        self.sources = sources;
        self.cursors = cursors;
        self.committed = committed;
        self.current = current;
    }

    fn find_model(sources: &[ProviderModels], id: &str) -> Option<(usize, usize)> {
        sources.iter().enumerate().find_map(|(page, group)| {
            group
                .models
                .iter()
                .position(|model| model.id == id)
                .map(|row| (page, row))
        })
    }

    /// Preselect the session's current model id: provider page, model row and
    /// `●` mark. Unknown / absent id falls back to the first page / row
    /// without a mark (the frontend never invents an id).
    fn preselect(&mut self, model_id: Option<&str>) {
        let Some(model_id) = model_id.filter(|id| !id.trim().is_empty()) else {
            return;
        };
        let Some((page, row)) = Self::find_model(&self.sources, model_id) else {
            return;
        };
        self.current = page;
        self.cursors[page] = row;
        self.committed[page] = Some(row);
    }

    /// Handle one key event. `Esc` cancels the panel — the app owns closing.
    pub fn handle_key(&mut self, key: KeyEvent) -> ModelPanelAction {
        match key.code {
            KeyCode::Left => {
                self.move_page(-1);
                ModelPanelAction::None
            }
            KeyCode::Right => {
                self.move_page(1);
                ModelPanelAction::None
            }
            KeyCode::Up => {
                self.move_cursor(-1);
                ModelPanelAction::None
            }
            KeyCode::Down => {
                self.move_cursor(1);
                ModelPanelAction::None
            }
            KeyCode::Enter => self.apply_current(),
            KeyCode::Esc => ModelPanelAction::Cancel,
            _ => ModelPanelAction::None,
        }
    }

    /// Enter: apply the highlighted model id. No-op on an empty model list —
    /// there is nothing to apply, and the user can still switch providers.
    fn apply_current(&mut self) -> ModelPanelAction {
        let page = self.current_page();
        let Some(group) = self.sources.get(page) else {
            return ModelPanelAction::None;
        };
        let Some(detail) = group.models.get(self.cursor_at(page)) else {
            return ModelPanelAction::None;
        };
        ModelPanelAction::Apply {
            model_id: detail.id.clone(),
        }
    }

    // ── Rendering accessors ─────────────────────────────────────

    /// Provider groups (tab bar + rows source).
    pub fn sources(&self) -> &[ProviderModels] {
        &self.sources
    }

    /// Model declarations of the active provider.
    pub fn models(&self) -> &[ModelDetail] {
        self.sources
            .get(self.current_page())
            .map_or(&[], |group| group.models.as_slice())
    }

    /// Name of the active provider page ("" when the catalog is empty) — the
    /// card title / rail header label.
    pub fn provider(&self) -> &str {
        self.sources
            .get(self.current_page())
            .map_or("", |group| group.provider.as_str())
    }

    /// Model declaration of a row on the active provider page (`None` out of
    /// range) — the data columns and the detail line read it.
    pub fn model_at(&self, row: usize) -> Option<&ModelDetail> {
        self.sources
            .get(self.current_page())
            .and_then(|group| group.models.get(row))
    }

    /// Display label for a row on the active provider page: the model's
    /// declared `display_name` when present (non-empty), otherwise its call
    /// name. Rendering-only — Apply / cursor / mark keep resolving by the id
    /// (`models()`), so the identity layer never sees this.
    pub fn label_at(&self, row: usize) -> &str {
        self.model_at(row)
            .map_or("", |detail| detail.display_label())
    }

    /// The session's active model as the card's title bar wants it:
    /// `(display label, provider)` of the marked row. `None` when no row is
    /// marked (identify miss) — the card then shows a plain border rather than
    /// inventing a model.
    pub fn current_mark(&self) -> Option<(&str, &str)> {
        self.sources.iter().enumerate().find_map(|(page, group)| {
            let detail = group.models.get(self.committed_at(page)?)?;
            Some((detail.display_label(), group.provider.as_str()))
        })
    }

    /// Cursor row on the active provider.
    pub fn cursor(&self) -> usize {
        self.cursor_at(self.current_page())
    }
}

/// ModelPanel as a selection-panel adapter: each provider is an options page
/// (its models), all pages kernel-navigated — no custom pages.
impl SelectionPanel for ModelPanel {
    fn page_count(&self) -> usize {
        self.sources.len()
    }

    fn page_kind(&self, page: usize) -> PageKind {
        PageKind::Options {
            rows: self.sources.get(page).map_or(0, |group| group.models.len()),
        }
    }

    fn current_page(&self) -> usize {
        self.current
    }

    fn set_current_page(&mut self, page: usize) {
        self.current = page;
    }

    fn cursor_at(&self, page: usize) -> usize {
        self.cursors.get(page).copied().unwrap_or(0)
    }

    fn set_cursor_at(&mut self, page: usize, row: usize) {
        if let Some(cursor) = self.cursors.get_mut(page) {
            *cursor = row;
        }
    }

    fn committed_at(&self, page: usize) -> Option<usize> {
        self.committed.get(page).copied().flatten()
    }

    fn set_committed_at(&mut self, page: usize, row: Option<usize>) {
        if let Some(slot) = self.committed.get_mut(page) {
            *slot = row;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::KeyModifiers;

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn detail(id: &str, name: &str) -> ModelDetail {
        ModelDetail {
            id: id.into(),
            name: name.into(),
            display_name: None,
            description: None,
            context_window_tokens: None,
            keep_recent_tokens: None,
            capabilities: Default::default(),
        }
    }

    /// Provider group where each model's id equals its name.
    fn group(provider: &str, models: &[&str]) -> ProviderModels {
        ProviderModels {
            provider: provider.into(),
            models: models.iter().map(|m| detail(m, m)).collect(),
        }
    }

    /// Provider group declaring a display label for the given model id.
    fn group_with_labels(
        provider: &str,
        models: &[&str],
        labels: &[(&str, &str)],
    ) -> ProviderModels {
        ProviderModels {
            provider: provider.into(),
            models: models
                .iter()
                .map(|id| {
                    let label = labels
                        .iter()
                        .find(|(model, _)| model == id)
                        .map(|(_, label)| (*label).to_string());
                    ModelDetail {
                        id: (*id).to_string(),
                        name: (*id).to_string(),
                        display_name: label,
                        description: None,
                        context_window_tokens: None,
                        keep_recent_tokens: None,
                        capabilities: Default::default(),
                    }
                })
                .collect(),
        }
    }

    /// Two providers exposing same-named models under **different ids**.
    fn same_name_sources() -> Vec<ProviderModels> {
        vec![
            ProviderModels {
                provider: "dashscope".into(),
                models: vec![detail("shared-a", "shared"), detail("only-a", "only-a")],
            },
            ProviderModels {
                provider: "dashscope-openai".into(),
                models: vec![detail("shared-b", "shared"), detail("only-b", "only-b")],
            },
        ]
    }

    // ── Id-keyed apply ──────────────────────────────────────────

    #[test]
    fn apply_carries_the_id_of_the_selected_row() {
        let mut panel = ModelPanel::new(same_name_sources(), None);
        // Second page, first row: the same *name* as the first page's `shared`,
        // but its own id — the tab the user selected decides.
        panel.handle_key(key(KeyCode::Right));
        assert_eq!(
            panel.handle_key(key(KeyCode::Enter)),
            ModelPanelAction::Apply {
                model_id: "shared-b".into(),
            }
        );
    }

    #[test]
    fn page_switch_clamps_and_keeps_per_provider_cursor() {
        let mut panel = ModelPanel::new(same_name_sources(), None);
        panel.handle_key(key(KeyCode::Down)); // provider 0 → row 1 (only-a)
        panel.handle_key(key(KeyCode::Right)); // provider 1
        panel.handle_key(key(KeyCode::Down)); // → row 1 (only-b)
        panel.handle_key(key(KeyCode::Left)); // back to provider 0
        assert_eq!(panel.cursor(), 1, "provider 0 keeps its cursor");
        assert_eq!(
            panel.handle_key(key(KeyCode::Enter)),
            ModelPanelAction::Apply {
                model_id: "only-a".into(),
            }
        );
        // ← at the first provider stays put; → walks back to the second one
        // with its remembered cursor.
        panel.handle_key(key(KeyCode::Left));
        assert_eq!(panel.current_page(), 0, "clamped at the first provider");
        panel.handle_key(key(KeyCode::Right));
        assert_eq!(panel.cursor(), 1);
        assert_eq!(
            panel.handle_key(key(KeyCode::Enter)),
            ModelPanelAction::Apply {
                model_id: "only-b".into(),
            }
        );
    }

    // ── Preselect (by id) ───────────────────────────────────────

    #[test]
    fn preselects_current_id_with_marker() {
        let panel = ModelPanel::new(same_name_sources(), Some("only-b"));
        assert_eq!(panel.current_page(), 1, "opens on the id's provider");
        assert_eq!(panel.cursor(), 1, "cursor on the current model");
        assert_eq!(
            panel.committed_at(1),
            Some(1),
            "the current model carries the ● mark"
        );
        assert_eq!(panel.committed_at(0), None, "other pages are unmarked");
    }

    #[test]
    fn unknown_id_falls_back_to_the_first_page() {
        let panel = ModelPanel::new(same_name_sources(), Some("nope"));
        assert_eq!(panel.current_page(), 0);
        assert_eq!(panel.cursor(), 0);
        assert_eq!(panel.committed_at(0), None);
    }

    #[test]
    fn missing_or_blank_id_falls_back_to_the_first_page() {
        // id 缺失（metadata 无 id）：没有可匹配的引用词 → 无标记（不发明 id）。
        let panel = ModelPanel::new(same_name_sources(), None);
        assert_eq!(panel.current_page(), 0);
        assert_eq!(panel.cursor(), 0);
        assert_eq!(panel.committed_at(0), None);

        let panel = ModelPanel::new(same_name_sources(), Some("   "));
        assert_eq!(panel.current_page(), 0);
        assert_eq!(panel.committed_at(0), None);
    }

    /// 同名模型跨 provider：id 各自独立 → 各自独立预选（旧世界靠 (provider, name)
    /// 消歧，现在 id 本身就是消歧结果）。
    #[test]
    fn same_name_models_are_preselected_by_their_own_ids() {
        let panel = ModelPanel::new(same_name_sources(), Some("shared-b"));
        assert_eq!(panel.current_page(), 1);
        assert_eq!(panel.committed_at(1), Some(0));
        let panel = ModelPanel::new(same_name_sources(), Some("shared-a"));
        assert_eq!(panel.current_page(), 0);
        assert_eq!(panel.committed_at(0), Some(0));
    }

    // ── Empty page ──────────────────────────────────────────────

    #[test]
    fn empty_model_list_page_does_not_apply_and_can_be_left() {
        let sources = vec![group("full", &["m1"]), group("empty", &[])];
        let mut panel = ModelPanel::new(sources, None);
        panel.handle_key(key(KeyCode::Right)); // → empty page
        assert_eq!(panel.models().len(), 0);
        assert_eq!(
            panel.handle_key(key(KeyCode::Enter)),
            ModelPanelAction::None,
            "Enter on an empty page must not produce a request"
        );
        panel.handle_key(key(KeyCode::Up)); // cursor stays put
        assert_eq!(panel.cursor(), 0);
        panel.handle_key(key(KeyCode::Left)); // can move on
        assert_eq!(panel.current_page(), 0, "back to the full page");
    }

    // ── Render-facing accessors ─────────────────────────────────

    #[test]
    fn render_accessors_read_the_active_page() {
        let panel = ModelPanel::new(same_name_sources(), None);
        assert_eq!(panel.provider(), "dashscope");
        assert_eq!(panel.model_at(0).map(|d| d.id.as_str()), Some("shared-a"));
        assert_eq!(panel.label_at(0), "shared");
        assert_eq!(panel.model_at(99), None);
        assert_eq!(panel.label_at(99), "");

        // The active page follows the cursor's page, not the committed mark.
        let mut panel = ModelPanel::new(same_name_sources(), None);
        panel.handle_key(key(KeyCode::Right));
        assert_eq!(panel.provider(), "dashscope-openai");
        assert_eq!(panel.model_at(0).map(|d| d.id.as_str()), Some("shared-b"));
    }

    #[test]
    fn empty_catalog_has_no_provider_and_no_models() {
        let panel = ModelPanel::new(vec![], None);
        assert_eq!(panel.provider(), "");
        assert_eq!(panel.model_at(0), None);
        assert_eq!(panel.current_mark(), None);
    }

    /// The card's title status: the marked row's display label and its
    /// provider — `None` when nothing is marked (id miss).
    #[test]
    fn current_mark_is_the_committed_row_and_its_provider() {
        let panel = ModelPanel::new(same_name_sources(), Some("only-b"));
        assert_eq!(
            panel.current_mark(),
            Some(("only-b", "dashscope-openai")),
            "the mark's row, on the mark's page"
        );

        let panel = ModelPanel::new(same_name_sources(), None);
        assert_eq!(panel.current_mark(), None, "no mark, no status");
    }

    #[test]
    fn current_mark_prefers_the_declared_display_label() {
        let sources = vec![group_with_labels(
            "qoder",
            &["dfmodel"],
            &[("dfmodel", "DeepSeek-Flash")],
        )];
        let panel = ModelPanel::new(sources, Some("dfmodel"));
        assert_eq!(panel.current_mark(), Some(("DeepSeek-Flash", "qoder")));
    }

    // ── Display labels (display_name) ───────────────────────────

    #[test]
    fn label_at_prefers_display_name_and_falls_back_to_call_name() {
        let sources = vec![group_with_labels(
            "qoder",
            &["dfmodel", "bare"],
            &[("dfmodel", "DeepSeek-Flash")],
        )];
        let panel = ModelPanel::new(sources, None);
        assert_eq!(panel.label_at(0), "DeepSeek-Flash");
        assert_eq!(
            panel.label_at(1),
            "bare",
            "uncovered model falls back to its call name"
        );
    }

    #[test]
    fn label_at_tolerates_empty_page_and_out_of_range_row() {
        let panel = ModelPanel::new(vec![group("empty", &[])], None);
        assert_eq!(panel.label_at(0), "");
        assert_eq!(panel.label_at(99), "");
        let panel = ModelPanel::new(vec![], None);
        assert_eq!(panel.label_at(0), "");
    }

    /// The identity layer is untouched: with display names present, the
    /// cursor and the applied value still resolve by the id.
    #[test]
    fn apply_uses_the_id_even_when_display_names_exist() {
        let mut panel = ModelPanel::new(
            vec![group_with_labels(
                "qoder",
                &["dfmodel", "other"],
                &[("dfmodel", "DeepSeek-Flash")],
            )],
            Some("dfmodel"),
        );
        assert_eq!(
            panel.label_at(panel.cursor()),
            "DeepSeek-Flash",
            "row renders the display name"
        );
        assert_eq!(
            panel.handle_key(key(KeyCode::Enter)),
            ModelPanelAction::Apply {
                model_id: "dfmodel".into(),
            },
            "Apply carries the id, never the display name"
        );
    }

    /// id ≠ name：行渲染调用名/展示名，Apply 发 id。
    #[test]
    fn apply_carries_the_id_when_it_differs_from_the_call_name() {
        let sources = vec![ProviderModels {
            provider: "qoder".into(),
            models: vec![ModelDetail {
                id: "ds-flash".into(),
                name: "dfmodel-2026".into(),
                display_name: Some("DeepSeek-Flash".into()),
                description: None,
                context_window_tokens: None,
                keep_recent_tokens: None,
                capabilities: Default::default(),
            }],
        }];
        let mut panel = ModelPanel::new(sources, Some("ds-flash"));
        assert_eq!(panel.committed_at(0), Some(0), "id 匹配预选");
        assert_eq!(
            panel.handle_key(key(KeyCode::Enter)),
            ModelPanelAction::Apply {
                model_id: "ds-flash".into(),
            },
            "值 = id（不是调用名、不是展示名）"
        );
    }

    // ── Esc / other keys ────────────────────────────────────────

    #[test]
    fn esc_cancels_without_applying() {
        let mut panel = ModelPanel::new(same_name_sources(), None);
        assert_eq!(
            panel.handle_key(key(KeyCode::Esc)),
            ModelPanelAction::Cancel
        );
    }

    #[test]
    fn unrelated_keys_are_ignored() {
        let mut panel = ModelPanel::new(same_name_sources(), None);
        for code in [KeyCode::Char('x'), KeyCode::Tab, KeyCode::Home] {
            assert_eq!(panel.handle_key(key(code)), ModelPanelAction::None);
        }
        assert_eq!(panel.current_page(), 0);
    }

    // ── Refresh ─────────────────────────────────────────────────

    #[test]
    fn refresh_keeps_page_cursor_and_marker() {
        let mut panel = ModelPanel::new(same_name_sources(), Some("only-b"));
        let refreshed = vec![
            group("dashscope", &["shared-a", "only-a", "new-a"]),
            group("dashscope-openai", &["shared-b", "only-b", "new-b"]),
        ];
        panel.set_sources(refreshed);
        assert_eq!(panel.current_page(), 1);
        assert_eq!(panel.cursor(), 1);
        assert_eq!(panel.committed_at(1), Some(1));
    }

    /// 刷新按 **id** 重解析：目录重排后光标与标记跟的是同一个模型（不是同一行号）。
    #[test]
    fn refresh_tracks_the_id_across_reordering() {
        let mut panel = ModelPanel::new(vec![group("p", &["a", "b", "c"])], Some("c"));
        panel.handle_key(key(KeyCode::Up)); // cursor → b
        panel.handle_key(key(KeyCode::Up)); // cursor → a
        assert_eq!(panel.cursor(), 0, "cursor preselected a");
        // 重排 + 插入：a 与 c 都换了行号。
        panel.set_sources(vec![group("p", &["new", "a", "b", "c"])]);
        assert_eq!(panel.cursor(), 1, "cursor follows a's new row");
        assert_eq!(panel.committed_at(0), Some(3), "the mark follows the c id");
    }

    #[test]
    fn refresh_restores_highlight_and_mark_before_rendering() {
        use crate::config::ThemePalette;
        use crate::ui::cells::model_picker::model_picker_lines;

        let mut panel = ModelPanel::new(
            vec![
                group("alpha", &["M-base", "T-goal"]),
                group("beta", &["B-other"]),
            ],
            Some("M-base"),
        );
        panel.handle_key(key(KeyCode::Down));
        panel.set_sources(vec![
            group("alpha", &["A-alt"]),
            group("beta", &["B-other", "M-base", "T-goal"]),
        ]);
        assert_eq!(panel.provider(), "beta");
        assert_eq!(panel.cursor(), 2);
        assert_eq!(panel.committed, vec![None, Some(1)]);
        for width in [56, 100] {
            let rows: Vec<_> = model_picker_lines(&panel, width, &ThemePalette::default())
                .into_iter()
                .map(|line| {
                    line.spans
                        .into_iter()
                        .map(|span| span.content)
                        .collect::<String>()
                })
                .collect();
            let row_marks: Vec<_> = rows
                .iter()
                .filter(|line| line.contains('●') && !line.contains("Model"))
                .collect();
            assert_eq!(row_marks.len(), 1, "{rows:?}");
            assert!(row_marks[0].contains("M-base"), "{rows:?}");
            assert!(
                rows.iter()
                    .any(|line| line.contains("❯ T-goal") && !line.contains('●')),
                "{rows:?}"
            );
        }
        panel.handle_key(key(KeyCode::Up));
        assert_eq!(
            panel.handle_key(key(KeyCode::Enter)),
            ModelPanelAction::Apply {
                model_id: "M-base".into()
            }
        );
    }

    #[test]
    fn refresh_moves_the_mark_without_stealing_the_highlight() {
        let mut panel = ModelPanel::new(
            vec![
                group("alpha", &["M-base", "T-goal"]),
                group("beta", &["B-other"]),
            ],
            Some("M-base"),
        );
        panel.handle_key(key(KeyCode::Down));
        panel.set_sources(vec![
            group("alpha", &["T-goal"]),
            group("beta", &["B-other", "M-base"]),
        ]);
        assert_eq!(panel.provider(), "alpha");
        assert_eq!(panel.cursor(), 0);
        assert_eq!(panel.committed, vec![None, Some(1)]);
        assert_eq!(panel.current_mark(), Some(("M-base", "beta")));
        panel.handle_key(key(KeyCode::Right));
        assert_eq!(panel.cursor(), 0);
        assert_eq!(panel.committed_at(panel.current_page()), Some(1));
    }

    #[test]
    fn refresh_follows_exact_id_through_consecutive_moves() {
        let mut panel = ModelPanel::new(
            vec![
                group("first", &["a", "b"]),
                group("second", &["c", "d"]),
                group("origin", &["goal"]),
            ],
            Some("goal"),
        );
        for _ in 0..2 {
            panel.handle_key(key(KeyCode::Left));
            panel.handle_key(key(KeyCode::Down));
        }
        panel.handle_key(key(KeyCode::Right));
        panel.handle_key(key(KeyCode::Right));
        panel.set_sources(vec![
            group("first", &["b", "a"]),
            group("second", &["c", "d", "goal"]),
            ProviderModels {
                provider: "origin".into(),
                models: vec![detail("other-id", "goal")],
            },
        ]);
        assert_eq!(panel.provider(), "second");
        assert_eq!(panel.cursor(), 2);
        assert_eq!(panel.cursor_at(0), 0);
        assert_eq!(panel.committed, vec![None, Some(2), None]);

        panel.set_sources(vec![
            group("first", &["a", "b"]),
            group("second", &["d"]),
            group("third", &["e"]),
            group("fourth", &["f"]),
            group("fifth", &["g"]),
            group("sixth", &["h"]),
            group("new", &["goal"]),
        ]);
        panel.set_sources(Vec::new());
        assert_eq!(panel.current_page(), 6);
        assert_eq!(panel.cursor_at(0), 1);
        assert_eq!(
            panel.committed,
            vec![None, None, None, None, None, None, Some(0)]
        );
        assert_eq!(
            panel.handle_key(key(KeyCode::Enter)),
            ModelPanelAction::Apply {
                model_id: "goal".into()
            }
        );
    }

    #[test]
    fn refresh_keeps_an_empty_active_page_when_the_highlight_is_deleted() {
        let mut panel = ModelPanel::new(vec![group("p", &["gone"])], Some("gone"));
        panel.set_sources(vec![group("other", &["a"]), group("p", &[])]);
        assert_eq!(panel.provider(), "p");
        assert_eq!(panel.committed, vec![None, None]);
        assert_eq!(
            panel.handle_key(key(KeyCode::Enter)),
            ModelPanelAction::None
        );
    }

    #[test]
    fn refresh_falls_back_when_the_current_page_vanishes() {
        let mut panel = ModelPanel::new(same_name_sources(), None);
        panel.handle_key(key(KeyCode::Right)); // page 1
        panel.set_sources(vec![group("dashscope", &["shared-a"])]);
        assert_eq!(panel.current_page(), 0, "missing provider → first page");
        assert_eq!(panel.cursor(), 0);
    }

    #[test]
    fn refresh_clamps_cursor_and_clears_vanished_mark() {
        let mut panel = ModelPanel::new(vec![group("p", &["a", "b", "c"])], Some("c"));
        panel.set_sources(vec![group("p", &["a"])]);
        assert_eq!(panel.cursor(), 0, "cursor clamps to the remaining row");
        assert_eq!(panel.committed_at(0), None, "vanished model loses its mark");
    }

    #[test]
    fn empty_refresh_keeps_the_last_good_data() {
        let mut panel = ModelPanel::new(same_name_sources(), None);
        panel.set_sources(vec![]);
        assert_eq!(panel.page_count(), 2);
        assert_eq!(panel.models().len(), 2);
    }

    // ── Window ──────────────────────────────────────────────────

    #[test]
    fn window_on_long_model_list_centers_the_cursor() {
        use crate::shared::panels::PANEL_WINDOW;
        use crate::shared::panels::window_range;
        let many: Vec<ModelDetail> = (0..8)
            .map(|i| detail(&format!("m{i}"), &format!("m{i}")))
            .collect();
        let mut panel = ModelPanel::new(
            vec![ProviderModels {
                provider: "p".into(),
                models: many,
            }],
            None,
        );
        for _ in 0..5 {
            panel.handle_key(key(KeyCode::Down));
        }
        let range = window_range(panel.cursor(), panel.models().len(), PANEL_WINDOW);
        assert_eq!(range, 3..8, "cursor (m5) centered in the window");
        assert!(range.contains(&panel.cursor()));
        // Clamped at the end: the last rows fill the window, the cursor moves
        // to the bottom slot instead of wrapping to the top.
        for _ in 0..5 {
            panel.handle_key(key(KeyCode::Down));
        }
        assert_eq!(panel.cursor(), 7, "cursor clamps at the last model");
        let range = window_range(panel.cursor(), panel.models().len(), PANEL_WINDOW);
        assert_eq!(range, 3..8);
    }
}
