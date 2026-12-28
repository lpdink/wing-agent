//! 帮助浮层（`?`）的内容：键盘全表转成终端排版。
//!
//! 四列（树 / 编辑器 / 问题清单 / 选择项）在 76 列的浮层里放不下，因此按**用途分组**
//! 重排 —— 键位一个不少，只是同一行的归属从「列」变成「节」。
//!
//! 保存提示固定在第一行，正文按实际宽度折行后翻阅。

use ratatui::buffer::Buffer;
use ratatui::layout::{Margin, Rect};
use ratatui::style::Modifier;
use ratatui::style::Style;
use ratatui::text::Line;
use ratatui::text::Span;

use crate::config::ThemePalette;

use super::text::LineBuf;
use super::text::{centered_box, display_width, draw_box, wrap_rows};

const SAVE_NOTE: &str = "改动只在按 s 保存后才落盘。";

/// 浮层宽度上限（再宽也读不动；更窄的终端按可用宽度缩）。
pub(crate) const HELP_WIDTH: u16 = 76;

/// 键位列宽（`Ctrl+R` 6 列 + 空白）。
const KEY_COLUMN: usize = 12;

/// 帮助表格的一行。
enum HelpRow {
    /// 分节标题。
    Section(&'static str),
    /// 一个键（或一组键）+ 它的作用。
    Key(&'static str, &'static str),
}

/// 键位表（顺序 = 使用频率）。
const TABLE: &[HelpRow] = &[
    HelpRow::Section("两栏"),
    HelpRow::Key("Tab", "切栏（左栏分组 ↔ 右栏设置项）"),
    HelpRow::Key("← →", "回左栏 / 进右栏（右栏里仍是折叠、展开）"),
    HelpRow::Key("Esc", "右栏 → 左栏 → 关闭面板（脏则二次确认）"),
    HelpRow::Section("通用"),
    HelpRow::Key("↑ ↓", "移动光标 / 选择条目 / 选分组"),
    HelpRow::Key("Enter", "展开 / 切换 / 选择 / 编辑 / 新增 / 进右栏"),
    HelpRow::Key("Space", "切换 bool / 选中选项"),
    HelpRow::Key("s", "保存两边（Gateway + Interface）"),
    HelpRow::Key("/", "搜索（跨分组；Enter 保留 · Esc 恢复）"),
    HelpRow::Key("p", "问题清单（再按一次返回树）"),
    HelpRow::Key("R", "重新载入（丢弃本地改动）"),
    // Ctrl+R 只在有待重启的变更时（`restart_required` 非空）生效并出现在键位栏。
    HelpRow::Key("Ctrl+R", "立即重启网关（有待重启的变更时）"),
    HelpRow::Key("PgUp PgDn", "翻页；Home End 跳首尾"),
    HelpRow::Key("?", "帮助（再按 ? 或 Esc 关闭）"),
    HelpRow::Key("Ctrl+C", "双击退出 TUI（面板不吞）"),
    HelpRow::Section("右栏（设置项）"),
    HelpRow::Key("← →", "折叠 / 展开；enum 行循环切值"),
    HelpRow::Key("a", "给最近的列表新增一项"),
    HelpRow::Key("d", "删除列表项 / 清空标量（二次确认）"),
    HelpRow::Key("J K", "列表项下移 / 上移"),
    HelpRow::Key("r", "复位为默认（移除这一项）"),
    HelpRow::Section("编辑器"),
    HelpRow::Key("Enter", "提交（空缓冲 = 取消）"),
    HelpRow::Key("Esc", "取消编辑，缓冲丢弃"),
    HelpRow::Key("← →", "移动光标；Home End 行首行尾"),
    HelpRow::Key("Bksp Del", "删除字符；Ctrl+U 清空缓冲"),
    HelpRow::Section("问题清单 / 选择项"),
    HelpRow::Key("↑ ↓", "选择；Enter / → 跳到该字段 · Space 选中"),
    HelpRow::Key("← Esc", "返回（不选）"),
];

/// 同一份折行结果用于同步翻页窗口与绘制正文。
pub(super) struct HelpLayout {
    area: Rect,
    content: Rect,
    rows: Vec<Line<'static>>,
}

impl HelpLayout {
    pub(super) fn new(panel_area: Rect, palette: &ThemePalette) -> Self {
        let inner = panel_area.inner(Margin::new(1, 1));
        let area = centered_box(inner, HELP_WIDTH + 2, inner.height);
        let content = area.inner(Margin::new(1, 1));
        let width = content.width.saturating_sub(1) as usize;
        Self {
            area,
            content,
            rows: help_lines(palette, width),
        }
    }

    pub(super) fn visible_rows(&self) -> usize {
        self.content.height.saturating_sub(1) as usize
    }

    pub(super) fn total_rows(&self) -> usize {
        self.rows.len()
    }

    pub(super) fn draw(&self, offset: usize, palette: &ThemePalette, buf: &mut Buffer) {
        let visible = self.visible_rows();
        let start = offset.min(self.total_rows().saturating_sub(visible));
        let end = (start + visible).min(self.total_rows());
        let title = if visible > 0 && self.total_rows() > visible {
            let position = format!(
                "帮助 PgUp/PgDn Esc/? {}-{end}/{}",
                start + 1,
                self.total_rows()
            );
            let width = self.content.width.saturating_sub(2) as usize;
            if display_width(&position) <= width {
                position
            } else if width >= display_width("帮助 PgUp/PgDn Esc/?") {
                "帮助 PgUp/PgDn Esc/?".into()
            } else {
                "Esc/? ↑↓".into()
            }
        } else {
            "帮助 Esc/?".into()
        };
        let content = draw_box(self.area, &title, buf, palette);
        if content.is_empty() {
            return;
        }
        let width = content.width.saturating_sub(1);
        let note = Line::styled(SAVE_NOTE, Style::default().fg(palette.warning));
        buf.set_line(content.x, content.y, &note, width);
        for (index, line) in self.rows[start..end].iter().enumerate() {
            buf.set_line(content.x, content.y + 1 + index as u16, line, width);
        }
    }
}

fn help_lines(palette: &ThemePalette, width: usize) -> Vec<Line<'static>> {
    if width == 0 {
        return Vec::new();
    }
    let mut buf = LineBuf::new(width, usize::MAX);
    let section = Style::default()
        .fg(palette.dim)
        .add_modifier(Modifier::BOLD);
    let key = Style::default().fg(palette.accent);
    let text = Style::default().fg(palette.text);
    let indent = 2 + KEY_COLUMN;
    for row in TABLE {
        match row {
            HelpRow::Section(name) => {
                buf.blank();
                buf.prose(&format!("─ {name}"), section);
            }
            HelpRow::Key(keys, description) if width >= indent + 2 => {
                let padding = " ".repeat(KEY_COLUMN.saturating_sub(display_width(keys)));
                let mut wrapped = wrap_rows(description, width - indent, usize::MAX).into_iter();
                if let Some(first) = wrapped.next() {
                    buf.push(Line::from(vec![
                        Span::raw("  "),
                        Span::styled(*keys, key),
                        Span::raw(padding),
                        Span::styled(first, text),
                    ]));
                }
                for line in wrapped {
                    buf.text(&format!("{:indent$}{line}", ""), text);
                }
            }
            HelpRow::Key(keys, description) => {
                buf.prose(keys, key);
                buf.prose(description, text);
            }
        }
    }
    buf.take()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::settings::test_support as fx;

    fn texts(lines: &[Line<'static>]) -> Vec<String> {
        lines.iter().map(ToString::to_string).collect()
    }

    #[test]
    fn the_help_lists_every_key_from_the_design_table() {
        let lines = help_lines(&fx::palette(), 72);
        assert_eq!(lines.len(), 35);
        let joined = texts(&lines).join("\n");
        for key in [
            "↑ ↓",
            "← →",
            "Enter",
            "Space",
            "a",
            "d",
            "J K",
            "r",
            "s",
            "/",
            "p",
            "Tab",
            "R",
            "Ctrl+R",
            "PgUp PgDn",
            "Esc",
            "Ctrl+C",
            "Bksp Del",
        ] {
            assert!(joined.contains(key), "缺少键位 {key}：\n{joined}");
        }
        assert!(joined.contains("折叠 / 展开"), "{joined}");
        assert!(joined.contains("切栏"), "两栏的 Tab 语义：{joined}");
        assert!(joined.contains("回左栏"), "Esc 阶梯的第一级：{joined}");
    }

    #[test]
    fn tiny_help_boxes_keep_the_save_note_when_it_fits() {
        let palette = fx::palette();
        for height in 4..=6 {
            let area = Rect::new(0, 0, 40, height);
            let mut buf = Buffer::empty(area);
            let layout = HelpLayout::new(area, &palette);
            layout.draw(usize::MAX, &palette, &mut buf);
            assert_eq!(buf[(2, 2)].symbol() == "改", height >= 5);
        }
    }

    #[test]
    fn narrow_help_titles_keep_a_navigation_and_close_hint() {
        let palette = fx::palette();
        for (width, hint) in [(28, "PgUp/PgDn Esc/?"), (18, "Esc/? ↑↓")] {
            let area = Rect::new(0, 0, width, 12);
            let mut buf = Buffer::empty(area);
            HelpLayout::new(area, &palette).draw(0, &palette, &mut buf);
            let title: String = (0..width).map(|x| buf[(x, 1)].symbol()).collect();
            assert!(title.contains(hint), "{width}: {title}");
        }
    }

    #[test]
    fn narrow_rows_keep_each_key_and_description_in_order() {
        let lines = help_lines(&fx::palette(), 35);
        assert!(lines.len() > 35);
        let drawn: String = texts(&lines).concat();
        let mut expected = String::new();
        for row in TABLE {
            match row {
                HelpRow::Section(title) => {
                    expected.push('─');
                    expected.push_str(title);
                }
                HelpRow::Key(keys, description) => {
                    expected.push_str(keys);
                    expected.push_str(description);
                }
            }
        }
        let compact = |text: &str| {
            text.chars()
                .filter(|c| !c.is_whitespace())
                .collect::<String>()
        };
        assert_eq!(compact(&drawn), compact(&expected));
    }

    #[test]
    fn the_help_never_exceeds_its_box() {
        for width in [1usize, 2, 8, 16, 24, 35, 72] {
            for text in texts(&help_lines(&fx::palette(), width)) {
                assert!(display_width(&text) <= width, "w {width}: {text:?}");
            }
        }
    }
}
