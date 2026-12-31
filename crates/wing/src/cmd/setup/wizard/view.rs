use unicode_width::UnicodeWidthChar;

use super::*;

pub(super) fn draw_pending<B: Backend>(
    terminal: &mut Terminal<B>,
    palette: &ThemePalette,
    failure: Option<&str>,
    readiness: Readiness,
    quit_hint: bool,
) -> Result<()> {
    let warning = Style::default().fg(palette.warning);
    let mut lines = vec![Line::styled(
        "配置已保存",
        Style::default().fg(palette.success).bold(),
    )];
    if let Some(step) = failure {
        lines.push(Line::styled(format!("失败 · {step}"), warning));
    }
    if readiness == Readiness::QueryFailed {
        lines.push(Line::styled("网关状态查询失败", warning));
    } else if failure.is_none() {
        lines.push(Line::styled("网关未就绪", warning));
    }
    lines.push(Line::styled(
        "wing config doctor",
        Style::default().fg(palette.accent),
    ));
    let keys = if quit_hint {
        "再按一次 Ctrl+C 退出"
    } else {
        "Enter 复查  Esc 退出"
    };
    lines.push(Line::styled(keys, Style::default().fg(palette.text)));
    crate::tui::draw_frame(terminal, |frame| {
        let area = frame.area();
        let width = area.width.min(36);
        let x = area.x + (area.width - width) / 2;
        let y = area.y + area.height.saturating_sub(lines.len() as u16) / 2;
        frame.render_widget(
            Paragraph::new(lines),
            Rect::new(x, y, width, area.bottom() - y),
        );
    })
    .map_err(|e| anyhow!("terminal draw failed: {e}"))
}

impl Wizard {
    pub(super) fn draw<B: Backend>(
        &self,
        terminal: &mut Terminal<B>,
        palette: &ThemePalette,
        note: Option<&Note>,
    ) -> Result<()> {
        crate::tui::draw_frame(terminal, |frame| self.render(frame, palette, note))
            .map_err(|e| anyhow!("terminal draw failed: {e}"))
    }

    fn render(&self, frame: &mut Frame, palette: &ThemePalette, note: Option<&Note>) {
        let area = frame.area();
        let width = area.width.min(54);
        let art = area.height >= BACKPLATE_ROWS + 10 && area.width >= BACKPLATE_MIN_WIDTH;
        let height = if art { BACKPLATE_ROWS } else { 0 };
        let top = area.y + (area.height.saturating_sub(height + 10)) / 2;
        if art {
            draw_backplate(frame, Rect::new(area.x, top, area.width, height), palette);
        }
        let space = area.height - height;
        let wide = width >= 44;
        let accent = Style::default().fg(palette.accent).bold();
        let dim = Style::default().fg(palette.dim);
        let (title, hint) = match self.step {
            Step::Provider => ("1/4  选择服务", "下一步可改 Base URL"),
            Step::BaseUrl => ("2/4  Base URL", "回车用默认值，或粘贴地址"),
            Step::ApiKey => ("3/4  API Key", "粘贴密钥 · 存入网关配置"),
            Step::Model => ("4/4  模型名", "输入调用名 · 不联网测 Key"),
        };
        let mut lines = Vec::new();
        if space >= 5 {
            let brand = if wide {
                "Wing  /  首次配置     "
            } else if width >= 22 {
                "Wing  ·  "
            } else {
                ""
            };
            lines.push(Line::from(vec![
                Span::styled(brand, dim),
                Span::styled(title, accent),
            ]));
        }
        if space >= 10 {
            lines.push(Line::raw(""));
        }
        let preset = self.preset();
        if self.step == Step::Provider {
            for (i, option) in PRESETS.iter().enumerate() {
                let selected = i == self.selected;
                if space < 6 && !selected {
                    continue;
                }
                let mark = if selected { "❯" } else { " " };
                let mut row = Line::styled(
                    format!("{mark}  {:11}", option.label),
                    if selected { accent } else { dim },
                );
                if width >= 52 {
                    let api = if option.protocol == "anthropic" {
                        "Messages     "
                    } else {
                        "OpenAI 兼容  "
                    };
                    row.push_span(Span::styled(api, dim));
                }
                if wide {
                    row.push_span(Span::styled(option.base_url, dim));
                }
                lines.push(row);
            }
            if !wide && space >= 7 {
                lines.push(Line::styled(preset.base_url, dim));
            }
        } else {
            if space >= 6 {
                let context = match self.step {
                    Step::BaseUrl if preset.protocol == "anthropic" => "自动追加 /v1/messages",
                    Step::BaseUrl => "自动追加 /chat/completions",
                    _ => self.base_url(),
                };
                lines.push(Line::styled(context, dim));
            }
            let (field, placeholder) = match self.step {
                Step::BaseUrl => (&self.url, preset.base_url),
                Step::ApiKey => (&self.key, ""),
                Step::Model => (&self.model, ""),
                Step::Provider => unreachable!(),
            };
            let mut line = Line::styled("❯ ", accent);
            if field.value.is_empty() && !placeholder.is_empty() {
                line.push_span(Span::styled(placeholder, dim));
            } else {
                line.spans.extend(input_spans(
                    field,
                    self.step == Step::ApiKey,
                    width.saturating_sub(2),
                    palette,
                ));
            }
            lines.push(line);
        }
        if space >= 10 {
            lines.push(Line::raw(""));
        }
        if let Some(note) = note {
            lines.push(Line::styled(note.text.as_str(), note.style(palette)));
        } else if space >= 7 {
            lines.push(Line::styled(hint, dim));
        }
        if space >= 3 {
            let keys = match self.step {
                Step::Provider if wide => "↑↓ 选择  Enter 继续  Esc 退出",
                Step::Provider => "↑↓  Enter 继续  Esc 退出",
                Step::Model => "Enter 保存  Esc 返回",
                _ => "Enter 继续  Esc 返回",
            };
            let mut line = Line::styled(keys, Style::default().fg(palette.text));
            if wide && self.step != Step::Provider {
                line.push_span(Span::styled("  Ctrl+U 清空", dim));
            }
            lines.push(line);
        }
        let x = area.x + (area.width - width) / 2;
        let y = top + height;
        frame.render_widget(
            Paragraph::new(lines),
            Rect::new(x, y, width, area.bottom() - y),
        );
    }
}

/// 按显示宽度跟随光标，密钥在切片前就已遮蔽。
fn input_spans(
    field: &Field,
    secret: bool,
    width: u16,
    palette: &ThemePalette,
) -> Vec<Span<'static>> {
    let visible = if secret {
        "•".repeat(field.value.chars().count())
    } else {
        field.value.clone()
    };
    let (left, right) = visible.split_at(text_edit::char_to_byte(&visible, field.cursor));
    let mut remaining = usize::from(width.saturating_sub(2));
    let mut start = left.len();
    for (i, ch) in left.char_indices().rev() {
        let Some(rest) = remaining.checked_sub(ch.width().unwrap_or(0)) else {
            break;
        };
        remaining = rest;
        start = i;
    }
    let mut rest = right.chars();
    let cursor = rest.next().unwrap_or(' ');
    let text = Style::default().fg(palette.text);
    vec![
        Span::styled(left[start..].to_owned(), text),
        Span::styled(cursor.to_string(), text.reversed()),
        Span::styled(rest.as_str().to_owned(), text),
    ]
}
