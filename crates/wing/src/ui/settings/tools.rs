//! 工具选择使用整张卡片，搜索和当前工具的说明不随候选列表滚动。

use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};

use super::text::{clamp_line, display_width, single_row, wrap_rows};
use crate::config::ThemePalette;
use crate::render::markdown::truncate_left_to_display_width;
use crate::shared::panels::settings::ToolPicker;
use crate::shared::panels::window_range;
use crate::ui::panel::{cursor_span, label_style};

pub(super) fn header(picker: &ToolPicker, width: usize, palette: &ThemePalette) -> Line<'static> {
    let selected = format!(" · 已选 {}", picker.selected_count());
    let name = if picker.agent.is_empty() {
        &picker.path
    } else {
        &picker.agent
    };
    let path = format!(" · {}", name.replace(char::is_control, " "));
    clamp_line(
        Line::from(vec![
            Span::styled(" Agent 工具", label_style(true, palette)),
            Span::styled(selected, Style::default().fg(palette.success)),
            Span::styled(path, Style::default().fg(palette.dim)),
        ]),
        width,
    )
}

fn detail_rows(height: usize) -> usize {
    match height {
        0..=5 => 0,
        6..=8 => 1,
        _ => 2,
    }
}

pub(super) fn viewport(picker: &ToolPicker, height: usize) -> usize {
    if picker.conflict.is_some() {
        return height.saturating_sub(3);
    }
    height.saturating_sub(1 + usize::from(picker.status.is_some()) + detail_rows(height))
}

pub(super) fn lines(
    picker: &ToolPicker,
    width: usize,
    height: usize,
    palette: &ThemePalette,
) -> Vec<Line<'static>> {
    let dim = Style::default().fg(palette.dim);
    let accent = Style::default()
        .fg(palette.accent)
        .add_modifier(Modifier::BOLD);
    let mut lines = Vec::new();
    if let Some([first, second]) = &picker.conflict {
        let error = Style::default()
            .fg(palette.danger)
            .add_modifier(Modifier::BOLD);
        let pair = format!(" {first} ↔ {second}").replace(char::is_control, "�");
        if display_width(&pair) <= width {
            lines.push(Line::styled(" 模型名冲突，请取消一项", error));
            lines.push(Line::styled(pair, error));
        } else {
            // 长引用各占一行，优先保留能区分远程宿主的命名空间。
            for (prefix, name) in [(" 模型名冲突 · ", first), (" 请取消一项 · ", second)]
            {
                let name = single_row(
                    &name.replace(char::is_control, "�"),
                    width.saturating_sub(display_width(prefix)),
                );
                lines.push(Line::styled(format!("{prefix}{name}"), error));
            }
        }
    } else if let Some(status) = picker.status {
        lines.push(Line::styled(
            format!(" {status}"),
            Style::default().fg(palette.warning),
        ));
    }
    let counter = format!(
        "  {}/{}",
        if picker.len() == 0 {
            0
        } else {
            picker.cursor + 1
        },
        picker.len()
    );
    let query = if picker.query.is_empty() {
        "输入名称搜索".to_owned()
    } else {
        truncate_left_to_display_width(&picker.query, width.saturating_sub(4 + counter.len()))
    };
    let mut search = Line::from(vec![
        Span::styled(" / ", accent),
        Span::styled(query, if picker.query.is_empty() { dim } else { accent }),
        Span::styled("▏", accent),
        Span::styled(counter, dim),
    ]);
    if !picker.query.is_empty() && width >= search.width() + 14 {
        search.push_span(Span::styled("  Ctrl+U 清空", dim));
    }
    lines.push(search);
    if picker.len() == 0 {
        if picker.status.is_none() {
            lines.push(Line::styled(" 无匹配 · Ctrl+U 清空搜索", dim));
        }
        lines.push(Line::styled(" Esc 返回后按 a 手填引用", dim));
        return lines;
    }
    for index in window_range(picker.cursor, picker.len(), viewport(picker, height)) {
        let choice = picker.choice(index);
        let active = index == picker.cursor;
        let mut line = Line::from(vec![
            cursor_span(active, palette),
            if choice.selected {
                Span::styled("[✓] ", Style::default().fg(palette.success))
            } else {
                Span::styled("[ ] ", dim)
            },
            Span::styled(
                single_row(
                    &choice.reference.replace(char::is_control, "�"),
                    width.saturating_sub(6),
                ),
                label_style(active, palette),
            ),
        ]);
        if !choice.registered && picker.status.is_none() {
            line.push_span(Span::styled(
                "  未注册",
                Style::default().fg(palette.warning),
            ));
        } else if choice.registered && width >= 55 && width > line.width() + 15 {
            let pad = 32usize.min(width / 2).saturating_sub(line.width()).max(2);
            let desc = single_row(
                &choice.description,
                width.saturating_sub(line.width() + pad + 1),
            );
            line.push_span(Span::styled(format!("{}{desc}", " ".repeat(pad)), dim));
        }
        lines.push(line);
    }
    if picker.conflict.is_some() {
        return lines;
    }
    let active = picker.choice(picker.cursor);
    let detail = if !active.registered {
        format!("{}  已配置的引用，可保留或取消勾选", active.reference)
    } else if active.reference != active.alias {
        format!(
            "{}  →  {}  {}",
            active.reference, active.alias, active.description
        )
    } else {
        format!("{}  {}", active.reference, active.description)
    }
    .replace(char::is_control, "�");
    let rows = detail_rows(height);
    lines.resize(height.saturating_sub(rows), Line::default());
    for row in wrap_rows(&detail, width.saturating_sub(2), rows) {
        lines.push(Line::styled(
            format!(" {row}"),
            Style::default().fg(palette.text),
        ));
    }
    lines
}
