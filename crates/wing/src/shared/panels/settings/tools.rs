//! 日常设置中的 Agent 工具多选。候选按注册表 ref 区分，模型名只用于展示与检索。

use std::collections::{HashMap, HashSet};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use serde_json::Value;
use uuid::Uuid;
use wing_api_client::models::{ApplyScope, SettingKind, ToolsListResponse};

use super::{Root, Row, RowAction, SettingsAction, SettingsPanel, wrap_index};

// 与 gateway/internal/tools/selection.go 的 CanonicalRef 同步，仅合并内置命名空间。
fn canonical_ref(reference: &str) -> &str {
    reference
        .strip_prefix("default.")
        .filter(|name| !name.contains('.'))
        .unwrap_or(reference)
}

pub(crate) struct ToolChoice {
    pub reference: String,
    pub registered: bool,
    pub selected: bool,
    pub description: String,
    pub alias: String,
}

impl ToolChoice {
    fn new(reference: String, selected: bool) -> Self {
        Self {
            reference,
            selected,
            registered: false,
            description: String::new(),
            alias: String::new(),
        }
    }
}

pub(crate) struct ToolPicker {
    pub id: Uuid,
    pub path: String,
    pub agent: String,
    pub query: String,
    pub cursor: usize,
    pub status: Option<&'static str>,
    pub conflict: Option<[String; 2]>,
    existing: usize,
    choices: Vec<ToolChoice>,
    matches: Vec<usize>,
}

impl ToolPicker {
    fn open(path: String, agent: String, current: &[Value]) -> Self {
        let mut seen = HashSet::new();
        let choices: Vec<_> = current
            .iter()
            .filter_map(Value::as_str)
            .filter(|name| seen.insert(canonical_ref(name)))
            .map(|name| ToolChoice::new(name.to_owned(), true))
            .collect();
        Self {
            id: Uuid::new_v4(),
            path,
            agent,
            query: String::new(),
            cursor: 0,
            existing: choices.len(),
            conflict: None,
            status: Some("正在加载工具目录…"),
            matches: (0..choices.len()).collect(),
            choices,
        }
    }

    fn load(&mut self, response: Option<ToolsListResponse>) {
        let Some(response) = response else {
            self.status = Some("工具目录加载失败 · Esc 后重开重试");
            return;
        };
        self.status = response.tools.is_empty().then_some("暂无已注册工具");
        let mut indices: HashMap<_, _> = self
            .choices
            .iter()
            .enumerate()
            .map(|(i, choice)| (canonical_ref(&choice.reference).to_owned(), i))
            .collect();
        for tool in response.tools {
            let index = *indices
                .entry(canonical_ref(&tool.ref_field).to_owned())
                .or_insert_with(|| {
                    self.choices
                        .push(ToolChoice::new(tool.ref_field.clone(), false));
                    self.choices.len() - 1
                });
            let choice = &mut self.choices[index];
            choice.reference = tool.ref_field;
            choice.registered = true;
            choice.alias = tool.llm_name;
            choice.description = tool
                .description
                .chars()
                .take(400)
                .collect::<String>()
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ");
        }
        let active = self.matches.get(self.cursor).copied();
        self.filter();
        if let Some(index) = active.and_then(|i| self.matches.iter().position(|&m| m == i)) {
            self.cursor = index;
        }
    }

    // 既有引用排在新增候选之前。只有后出现的引用属于新增时，才是本次选择引入的冲突。
    fn new_conflict(&self) -> Option<[String; 2]> {
        let mut names = HashMap::new();
        for (index, choice) in self.choices.iter().enumerate() {
            if choice.selected
                && choice.registered
                && let Some(previous) = names.insert(&choice.alias, &choice.reference)
                && index >= self.existing
            {
                return Some([previous.clone(), choice.reference.clone()]);
            }
        }
        None
    }

    pub fn selected_count(&self) -> usize {
        self.choices.iter().filter(|c| c.selected).count()
    }

    pub fn len(&self) -> usize {
        self.matches.len()
    }

    pub fn choice(&self, index: usize) -> &ToolChoice {
        &self.choices[self.matches[index]]
    }

    fn filter(&mut self) {
        let needle = self.query.to_lowercase();
        self.matches = self
            .choices
            .iter()
            .enumerate()
            .filter_map(|(index, choice)| {
                (needle.is_empty()
                    || choice.reference.to_lowercase().contains(&needle)
                    || choice.alias.to_lowercase().contains(&needle))
                .then_some(index)
            })
            .collect();
        self.cursor = 0;
    }

    pub(super) fn paste(&mut self, text: &str) {
        self.query.push_str(text);
        self.filter();
    }

    fn key(&mut self, key: KeyEvent, page: usize) {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let last = self.len().saturating_sub(1);
        match key.code {
            KeyCode::Up => self.cursor = wrap_index(self.cursor, -1, self.len()),
            KeyCode::Down => self.cursor = wrap_index(self.cursor, 1, self.len()),
            KeyCode::Home => self.cursor = 0,
            KeyCode::End => self.cursor = last,
            KeyCode::PageUp => self.cursor = self.cursor.saturating_sub(page),
            KeyCode::PageDown => self.cursor = (self.cursor + page).min(last),
            KeyCode::Char(' ') => {
                if let Some(&index) = self.matches.get(self.cursor) {
                    self.choices[index].selected ^= true;
                    self.conflict = None;
                }
            }
            KeyCode::Char('/') if self.query.is_empty() => {}
            KeyCode::Backspace => {
                self.query.pop();
                self.filter();
            }
            KeyCode::Char('u' | 'U') if ctrl => {
                self.query.clear();
                self.filter();
            }
            KeyCode::Char(c)
                if !ctrl && !key.modifiers.contains(KeyModifiers::ALT) && !c.is_control() =>
            {
                self.query.push(c);
                self.filter();
            }
            _ => {}
        }
    }
}

impl SettingsPanel {
    /// 只有日常 TUI 接入在线工具目录。修复模式仍可直接展开并逐项编辑。
    pub(crate) fn with_tool_picker(mut self) -> Self {
        self.tool_picker_enabled = true;
        self
    }

    pub(crate) fn tool_picker(&self) -> Option<&ToolPicker> {
        self.tools.as_ref()
    }

    pub(crate) fn receive_tools(&mut self, id: Uuid, tools: Option<ToolsListResponse>) {
        if let Some(picker) = self.tools.as_mut().filter(|picker| picker.id == id) {
            picker.load(tools);
        }
    }

    pub(super) fn is_tool_list(&self, row: &Row) -> bool {
        self.tool_picker_enabled
            && row.root == Root::Gateway
            && row.action == RowAction::Expand
            && self.node(row.root, &row.path).is_some_and(|node| {
                node.path == "agents[].tools"
                    && node.kind == SettingKind::List
                    && node.editable
                    && node.apply != ApplyScope::Readonly
                    && node
                        .element
                        .as_ref()
                        .is_some_and(|item| item.kind == SettingKind::Str)
            })
            && self
                .doc
                .value(row.root, &row.path)
                .is_none_or(|v| v.is_array())
    }

    fn tools_at(&self, path: &str) -> &[Value] {
        self.doc
            .value(Root::Gateway, path)
            .and_then(Value::as_array)
            .map_or(&[], Vec::as_slice)
    }

    pub(super) fn open_tools(&mut self, row: &Row) {
        let name_path = format!("{}.name", row.path.trim_end_matches(".tools"));
        let agent = self
            .doc
            .value(row.root, &name_path)
            .and_then(Value::as_str)
            .unwrap_or_default();
        self.tools = Some(ToolPicker::open(
            row.path.clone(),
            agent.to_owned(),
            self.tools_at(&row.path),
        ));
    }

    pub(super) fn handle_tool_key(&mut self, key: KeyEvent) -> SettingsAction {
        let Some(mut picker) = self.tools.take() else {
            return SettingsAction::None;
        };
        match key.code {
            KeyCode::Esc => SettingsAction::None,
            KeyCode::Enter => {
                if let Some(conflict) = picker.new_conflict() {
                    picker.conflict = Some(conflict);
                    self.tools = Some(picker);
                    return SettingsAction::None;
                }
                let path = picker.path;
                let original = self.tools_at(&path);
                let removed: HashSet<_> = picker.choices[..picker.existing]
                    .iter()
                    .filter(|c| !c.selected)
                    .map(|c| canonical_ref(&c.reference))
                    .collect();
                // 保留原顺序、重复项和非字符串原件。同步重排后端问题及已有脏路径的下标。
                let mut values = Vec::new();
                let mut positions = Vec::new();
                for item in original {
                    let keep = item
                        .as_str()
                        .is_none_or(|name| !removed.contains(canonical_ref(name)));
                    positions.push(keep.then_some(values.len()));
                    if keep {
                        values.push(item.clone());
                    }
                }
                for choice in &picker.choices[picker.existing..] {
                    if choice.selected {
                        values.push(Value::String(choice.reference.clone()));
                    }
                }
                if values == original {
                    return SettingsAction::None;
                }
                self.remap_sets(Root::Gateway, &path, &|i| {
                    positions.get(i).copied().flatten()
                });
                self.write_value(
                    Root::Gateway,
                    &path,
                    Value::Array(values),
                    Some((Root::Gateway, path.clone())),
                )
            }
            _ => {
                picker.key(key, self.viewport_rows);
                self.tools = Some(picker);
                SettingsAction::None
            }
        }
    }
}
