//! Model picker cell — the `/model` card rendered inside the chat view.
//!
//! The picker lives in the transcript like the Ask panel and leaves no record:
//! the cell is removed the moment the user applies a model or closes the
//! panel. It is a **card** — rounded border, title bar, footer — because the
//! panel is a deliberate, transient surface, not a line of output:
//!
//! ```text
//! ╭─ Model ─────────────────────── ● DeepSeek-Flash · MacMachine ─╮
//! │                                                               │
//! │  dashscope    MacMachine    magpie                  4 models  │
//! │               ▔▔▔▔▔▔▔▔▔▔                                      │
//! │                                                               │
//! │  ❯ DeepSeek-Flash                    500k  vision  ● current  │
//! │    GLM-5.3                           500k  vision             │
//! │    Qwen3.8-max                       500k  vision             │
//! │    Qwen3.8-Flash                     500k  vision             │
//! │                                                               │
//! │  id dfmodel · keep 100k                                       │
//! │  ↑↓ move · ←→ provider · Enter apply · Esc close       1 / 4  │
//! ╰───────────────────────────────────────────────────────────────╯
//! ```
//!
//! One question per zone:
//!
//! - **title bar** — *where am I?* the session's active model and its
//!   provider (the `●` the rows reuse);
//! - **tab strip** — *which shelf?* the provider tabs, the active one
//!   underlined, the page's model count on the right;
//! - **rows** — *what are the options and how do they differ?* the display
//!   label plus the declared data columns (context window, vision) and a
//!   `● current` badge on the model the session is on;
//! - **detail line** — *what exactly is the highlighted row?* the declared
//!   `id` (the reference word configs and requests use), the compaction
//!   reserve, and the description when declared. It follows the cursor.
//!
//! # Geometry (product decisions)
//!
//! - The card hugs its content, capped at [`CARD_MAX_WIDTH`] and by the cell
//!   width minus a 2-column right margin (a border flush against the content
//!   edge reads as a layout bug, not a full-bleed panel).
//! - Column widths come from the **whole catalog**, never from the active
//!   page: switching providers never resizes the card, so the eye keeps its
//!   landmarks.
//! - The footer (key hints + position) takes part in the width maths, so a
//!   hint never wraps into the border.
//! - Degradation ladder, by the cell's available width:
//!   - `>= 64` **full** — detail line, `● current` badge, ctx + vision columns;
//!   - `42..64` **compact** — no detail line, bare `●`, shorter hints;
//!   - `< 42` **rail** — no border at all: a title line, the list, one hint
//!     line (a border that squeezes the rows is worse than no border);
//!   - a constrained card drops data columns (`vision` first, then ctx) until
//!     the label column can breathe ([`LABEL_MIN_WIDTH`]).
//! - Long labels clip with `…`; they never push the data columns around.
//!
//! Colors: `accent` marks the interactive state (active tab, cursor), `success`
//! the `●` current marker, `dim` all chrome — no other color is spent here, so
//! the card holds up on the `terminal` preset too.

use std::borrow::Cow;
use std::cmp::Reverse;
use std::ops::Range;

use ratatui::style::Modifier;
use ratatui::style::Style;
use ratatui::text::Line;
use ratatui::text::Span;
use unicode_width::UnicodeWidthStr;
use wing_api_client::models::ModelDetail;
use wing_api_client::models::ProviderModels;

use crate::config::ThemePalette;
use crate::render::markdown::elide_to_display_width;
use crate::shared::panels::PANEL_WINDOW;
use crate::shared::panels::SelectionPanel;
use crate::shared::panels::picker::ModelPanel;
use crate::shared::panels::window_range;
use crate::util::format::tokens_capacity;

/// The card never grows past this.
const CARD_MAX_WIDTH: usize = 88;
/// Below this available width the card drops the detail line.
const FULL_MIN_WIDTH: usize = 64;
/// Below this available width the border is dropped for the rail form.
const RAIL_MAX_WIDTH: usize = 42;
/// Columns of padding inside the border, on each side.
const PAD: usize = 2;
/// The cursor column (`❯ ` / blank), so labels never shift.
const CURSOR_WIDTH: usize = 2;
/// Gap between two columns.
const GAP: usize = 2;
/// The label column's floor while a data column can still be dropped.
const LABEL_MIN_WIDTH: usize = 12;
/// The `vision` capability column.
const VISION_TEXT: &str = "vision";
const VISION_WIDTH: usize = 6;
/// The `● current` badge column, and its compact form.
const BADGE_WIDTH: usize = 9;
const BADGE_COMPACT_WIDTH: usize = 1;
/// The footer's position zone (`NN / NN`) — reserved even when blank, so the
/// card width does not jump when a page crosses the window size.
const POS_WIDTH: usize = 7;
/// The tab strip's overflow glyphs (`‹` / `›`).
const MARK_LEFT: &str = "‹";
const MARK_RIGHT: &str = "›";
const MARKER_WIDTH: usize = 1;
const TAB_GAP: usize = 4;
/// The card's right margin inside the cell.
const RIGHT_MARGIN: usize = 2;

/// The empty page's one line of content — the width maths sizes the card for
/// it, so an explanation is never clipped.
const EMPTY_STATE: &str = "No models declared for this provider";

const HINT: &str = "↑↓ move · ←→ provider · Enter apply · Esc close";
const HINT_COMPACT: &str = "↑↓ move · ←→ provider · Enter · Esc";
const HINT_EMPTY: &str = "←→ provider · Esc close";
const HINT_MIN: &str = "↑↓ · Enter · Esc";

/// Render the picker for a cell `width` columns wide.
pub fn model_picker_lines(
    panel: &ModelPanel,
    width: u16,
    palette: &ThemePalette,
) -> Vec<Line<'static>> {
    let avail = width as usize;
    if avail == 0 {
        return vec![Line::from("")];
    }
    if avail < RAIL_MAX_WIDTH {
        return rail_lines(panel, avail, palette);
    }
    card_lines(panel, avail, palette)
}

// ── Data the render layer reads ─────────────────────────────────

/// Catalog metrics: the widest declared label and the widest `ctx` label, over
/// **every** provider. Stable per render, so tabs never resize the card.
fn catalog_metrics(panel: &ModelPanel) -> (usize, usize) {
    let mut max_label = 0;
    let mut max_ctx = 0;
    for group in panel.sources() {
        for detail in &group.models {
            max_label = max_label.max(detail.display_label().width());
            if let Some(tokens) = detail.context_window_tokens {
                max_ctx = max_ctx.max(tokens_capacity(tokens).width());
            }
        }
    }
    (max_label, max_ctx)
}

/// `4 models` / `1 model`.
fn count_text(models: usize) -> String {
    format!("{models} model{}", if models == 1 { "" } else { "s" })
}

/// Declared context window of a row (`""` when undeclared).
fn ctx_text(detail: &ModelDetail) -> String {
    detail
        .context_window_tokens
        .map(tokens_capacity)
        .unwrap_or_default()
}

// ── Row builder ─────────────────────────────────────────────────

/// Column alignment of [`Row::cell`].
#[derive(Clone, Copy)]
enum Align {
    Left,
    Right,
}

/// One row under construction: styled spans plus the display width painted so
/// far. Every fixed column goes through [`Row::cell`], so alignment is
/// arithmetic — never string padding that a double-width glyph could break.
struct Row {
    spans: Vec<Span<'static>>,
    width: usize,
}

impl Row {
    fn new() -> Self {
        Self {
            spans: Vec::new(),
            width: 0,
        }
    }

    /// Push `text` verbatim under `style`.
    fn push(&mut self, text: impl Into<String>, style: Style) {
        let text = text.into();
        self.width += text.width();
        self.spans.push(Span::styled(text, style));
    }

    /// Push `text` inside a fixed-width column.
    fn cell(&mut self, text: &str, style: Style, width: usize, align: Align) {
        let body = elide_to_display_width(text, width);
        let fill = width - body.width();
        match align {
            Align::Left => {
                self.push(body, style);
                self.push(" ".repeat(fill), Style::default());
            }
            Align::Right => {
                self.push(" ".repeat(fill), Style::default());
                self.push(body, style);
            }
        }
    }

    /// Pad the row to exactly `width` columns.
    fn fill(&mut self, width: usize) {
        if width > self.width {
            self.push(" ".repeat(width - self.width), Style::default());
        }
    }

    /// Close a bordered row at exactly `inner` columns. `band` paints the
    /// selection background across the whole row — padding columns included,
    /// since a half-lit row reads as a rendering bug.
    fn finish(mut self, inner: usize, band: bool, palette: &ThemePalette) -> Line<'static> {
        let border = Style::default().fg(palette.dim);
        let mut spans: Vec<Span<'static>> = if band {
            let bg = Style::default().bg(palette.selection_band());
            let fill = inner.saturating_sub(self.width);
            let mut painted: Vec<Span<'static>> = std::mem::take(&mut self.spans)
                .into_iter()
                .map(|span| Span::styled(span.content.into_owned(), span.style.patch(bg)))
                .collect();
            if fill > 0 {
                painted.push(Span::styled(" ".repeat(fill), bg));
            }
            painted
        } else {
            self.fill(inner);
            self.spans
        };
        spans.insert(0, Span::styled("│".to_string(), border));
        spans.push(Span::styled("│".to_string(), border));
        Line::from(spans)
    }

    /// Close a borderless row (rail form) at exactly `width` columns.
    fn finish_plain(mut self, width: usize) -> Line<'static> {
        self.fill(width);
        Line::from(self.spans)
    }
}

// ── Card ────────────────────────────────────────────────────────

/// Which data columns the card shows, and the label column they leave.
struct Columns {
    ctx: usize,
    vision: bool,
    label: usize,
}

impl Columns {
    /// Columns between the cursor and the badge (everything but the label).
    fn fixed(&self, badge: usize) -> usize {
        let ctx = if self.ctx > 0 { GAP + self.ctx } else { 0 };
        let vision = if self.vision { GAP + VISION_WIDTH } else { 0 };
        CURSOR_WIDTH + ctx + vision + GAP + badge
    }
}

fn card_lines(panel: &ModelPanel, avail: usize, palette: &ThemePalette) -> Vec<Line<'static>> {
    let full = avail >= FULL_MIN_WIDTH;
    let models = panel.models();
    let hint = if models.is_empty() {
        HINT_EMPTY
    } else if full {
        HINT
    } else {
        HINT_COMPACT
    };
    let badge = if full {
        BADGE_WIDTH
    } else {
        BADGE_COMPACT_WIDTH
    };
    let (plan, width) = column_plan(panel, avail, badge);
    let inner = width - 2;

    let mut lines = Vec::new();
    lines.push(title_line(panel, width, palette));
    lines.push(blank_line(inner, palette));
    lines.extend(tab_rows(panel, inner, palette));
    lines.push(blank_line(inner, palette));
    lines.extend(row_lines(panel, inner, &plan, badge, full, palette));
    lines.push(blank_line(inner, palette));
    if full {
        lines.push(detail_line(panel, inner, palette));
    }
    lines.push(footer_line(panel, inner, hint, palette));
    lines.push(bottom_line(inner, palette));
    lines.push(Line::from(""));
    lines
}

/// Card width and column plan: the widest of what the rows, the tab strip and
/// the footer need, capped by the card limit and the cell; data columns are
/// dropped (`vision` first, then ctx) until the label column can breathe.
fn column_plan(panel: &ModelPanel, avail: usize, badge: usize) -> (Columns, usize) {
    let (max_label, max_ctx) = catalog_metrics(panel);
    let models = panel.models();
    let hint = if models.is_empty() {
        HINT_EMPTY
    } else if avail >= FULL_MIN_WIDTH {
        HINT
    } else {
        HINT_COMPACT
    };
    let tabs_need = tab_strip_need(panel);
    let footer_need = PAD + hint.width() + GAP + pos_zone(panel) + PAD;
    let rows_need = |plan: &Columns| {
        if models.is_empty() {
            PAD + EMPTY_STATE.width() + PAD
        } else {
            PAD + plan.fixed(badge) + plan.label + PAD
        }
    };
    let has_vision = catalog_has_vision(panel);
    let cap = avail.saturating_sub(RIGHT_MARGIN).min(CARD_MAX_WIDTH);

    let plan_of = |ctx: usize, vision: bool| Columns {
        ctx,
        vision: vision && has_vision,
        label: max_label,
    };
    let fit = |plan: Columns| {
        // `need` is measured inside the borders; the card adds its own two.
        let need = rows_need(&plan).max(tabs_need).max(footer_need) + 2;
        let width = cap.min(need);
        let label = (width - 2 - 2 * PAD).saturating_sub(plan.fixed(badge));
        (plan, width, label)
    };
    for (ctx, vision) in [(max_ctx, true), (max_ctx, false), (0, false)] {
        let (plan, width, label) = fit(plan_of(ctx, vision));
        if label >= LABEL_MIN_WIDTH {
            return (Columns { label, ..plan }, width);
        }
    }
    // Last resort: no data columns at all, labels clip to whatever is left.
    let (plan, width, label) = fit(Columns {
        ctx: 0,
        vision: false,
        label: max_label,
    });
    (
        Columns {
            label: label.max(1),
            ..plan
        },
        width,
    )
}

/// Width the tab strip needs at its worst: the widest window **any** provider
/// could show (edge markers included) plus the widest page count. A maximum
/// over all windows, never a reading of the active one — otherwise the card
/// would resize by a column or two on every tab switch.
fn tab_strip_need(panel: &ModelPanel) -> usize {
    let sources = panel.sources();
    let widest_window = (0..sources.len().max(1))
        .map(|page| {
            strip_width(
                sources,
                window_range(page, sources.len(), PANEL_WINDOW),
                TAB_GAP,
            )
        })
        .max()
        .unwrap_or(0);
    let widest_count = sources
        .iter()
        .map(|group| count_text(group.models.len()).width())
        .max()
        .unwrap_or(0);
    PAD + widest_window + GAP + widest_count + PAD
}

/// Width of one visible window of the strip, markers included.
fn strip_width(sources: &[ProviderModels], range: Range<usize>, marker_gap: usize) -> usize {
    let markers = overflow_markers(&range, sources.len());
    let gaps = range.len().saturating_sub(1);
    let names: usize = sources[range]
        .iter()
        .map(|group| group.provider.width())
        .sum();
    names + markers * (MARKER_WIDTH + marker_gap) + gaps * TAB_GAP
}

fn overflow_markers(range: &Range<usize>, total: usize) -> usize {
    usize::from(range.start > 0) + usize::from(range.end < total)
}

/// Width reserved for the footer's position counter: the widest `N / N` any
/// page can produce, never below [`POS_WIDTH`]. Sized from the catalog, so a
/// page of 150 models cannot squeeze the counter out of a card whose width was
/// computed from a page of 9.
fn pos_zone(panel: &ModelPanel) -> usize {
    panel
        .sources()
        .iter()
        .map(|group| {
            let models = group.models.len();
            if models == 0 {
                0
            } else {
                format!("{models} / {models}").width()
            }
        })
        .max()
        .unwrap_or(0)
        .max(POS_WIDTH)
}

/// Whether any model in the catalog declares the vision capability.
fn catalog_has_vision(panel: &ModelPanel) -> bool {
    panel
        .sources()
        .iter()
        .flat_map(|group| &group.models)
        .any(|detail| detail.capabilities.vision)
}

fn blank_line(inner: usize, palette: &ThemePalette) -> Line<'static> {
    Row::new().finish(inner, false, palette)
}

/// `╭─ Model ──────…────── ● <label> · <provider> ─╮`
///
/// The status segment gives the rows' `●` its meaning and answers "what am I
/// on?" before the user reads a single row; it is dropped (leaving a plain
/// border) when the card is too narrow to carry it.
fn title_line(panel: &ModelPanel, width: usize, palette: &ThemePalette) -> Line<'static> {
    let dim = Style::default().fg(palette.dim);
    let text = Style::default()
        .fg(palette.text)
        .add_modifier(Modifier::BOLD);
    let label_style = Style::default().fg(palette.text);
    let success = Style::default().fg(palette.success);
    let head = " Model ";
    let mark = panel.current_mark();

    // `with_provider` marks the full status segment; the short one drops the provider (the active tab still shows
    // it). The fixed prefix is `╭` + `─` + ` Model ` plus the closing `╮` — a status segment only goes in while
    // 3 dashes survive.
    let prefix = head.width() + 2;
    const MIN_DASHES: usize = 3;
    let mut chosen: Option<(String, bool)> = None;
    if let Some((label, provider)) = mark {
        for candidate in [
            (format!(" ● {label} · {provider} ─"), true),
            (format!(" ● {label} ─"), false),
        ] {
            if prefix + MIN_DASHES + candidate.0.width() < width {
                chosen = Some(candidate);
                break;
            }
        }
    }
    let suffix_width = chosen.as_ref().map_or(1, |(s, _)| s.width());
    let dashes = width.saturating_sub(prefix + suffix_width + 1);

    let mut spans = vec![
        Span::styled("╭".to_string(), dim),
        Span::styled("─".to_string(), dim),
        Span::styled(head.to_string(), text),
        Span::styled("─".repeat(dashes), dim),
    ];
    match (chosen, mark) {
        (Some((_, with_provider)), Some((label, provider))) => {
            spans.push(Span::styled(" ".to_string(), dim));
            spans.push(Span::styled("●".to_string(), success));
            spans.push(Span::styled(" ".to_string(), dim));
            spans.push(Span::styled(label.to_string(), label_style));
            spans.push(Span::styled(
                if with_provider {
                    format!(" · {provider} ")
                } else {
                    " ".to_string()
                },
                dim,
            ));
            spans.push(Span::styled("─".to_string(), dim));
        }
        _ => spans.push(Span::styled("─".to_string(), dim)),
    }
    spans.push(Span::styled("╮".to_string(), dim));
    Line::from(spans)
}

fn bottom_line(inner: usize, palette: &ThemePalette) -> Line<'static> {
    let dim = Style::default().fg(palette.dim);
    Line::from(vec![
        Span::styled("╰".to_string(), dim),
        Span::styled("─".repeat(inner), dim),
        Span::styled("╯".to_string(), dim),
    ])
}

struct TabStrip<'a> {
    range: Range<usize>,
    left: bool,
    right: bool,
    marker_gap: usize,
    active_name: Cow<'a, str>,
    ordinal: String,
}

fn tab_strip(panel: &ModelPanel, budget: usize) -> Option<TabStrip<'_>> {
    let sources = panel.sources();
    let current = panel.current_page();
    let name = sources.get(current)?.provider.as_str();
    let window = window_range(current, sources.len(), PANEL_WINDOW);
    // Keep the largest fitting slice around the active provider, with balanced neighbors.
    let range = (window.start..=current)
        .flat_map(|start| (current + 1..=window.end).map(move |end| start..end))
        .filter_map(|range| {
            let minimum = strip_width(sources, range.clone(), 0);
            let spare = budget.checked_sub(minimum)?;
            let markers = overflow_markers(&range, sources.len());
            Some((range, (spare / markers.max(1)).min(TAB_GAP)))
        })
        .max_by_key(|(range, _)| {
            let imbalance = (current - range.start).abs_diff(range.end - current - 1);
            (range.len(), Reverse(imbalance), Reverse(range.start))
        });
    if let Some((range, marker_gap)) = range {
        return Some(TabStrip {
            left: range.start > 0,
            right: range.end < sources.len(),
            range,
            marker_gap,
            active_name: Cow::Borrowed(name),
            ordinal: String::new(),
        });
    }

    let clipped = name.width() > budget;
    let ordinal = if clipped {
        format!(" {}/{}", current + 1, sources.len())
    } else {
        String::new()
    };
    // A clipped name needs at least the ellipsis as well as the page ordinal.
    let reserved = if clipped {
        ordinal.len() + 1
    } else {
        name.width()
    };
    let marker_budget = budget.saturating_sub(reserved);
    let left = current > 0 && marker_budget >= MARKER_WIDTH;
    let right =
        current + 1 < sources.len() && marker_budget >= (usize::from(left) + 1) * MARKER_WIDTH;
    let markers = usize::from(left) + usize::from(right);
    let marker_gap = ((marker_budget - markers * MARKER_WIDTH) / markers.max(1)).min(if clipped {
        1
    } else {
        TAB_GAP
    });
    let name_budget = budget.saturating_sub(ordinal.len() + markers * (MARKER_WIDTH + marker_gap));
    Some(TabStrip {
        range: current..current + 1,
        left,
        right,
        marker_gap,
        active_name: if clipped {
            Cow::Owned(elide_to_display_width(name, name_budget))
        } else {
            Cow::Borrowed(name)
        },
        ordinal,
    })
}

/// Tab strip + the `▔` underline row.
fn tab_rows(panel: &ModelPanel, inner: usize, palette: &ThemePalette) -> Vec<Line<'static>> {
    let dim = Style::default().fg(palette.dim);
    let accent = Style::default()
        .fg(palette.accent)
        .add_modifier(Modifier::BOLD);
    let mut tabs = Row::new();
    let mut underline = Row::new();
    tabs.fill(PAD);
    if let Some(strip) = tab_strip(panel, inner - 2 * PAD) {
        if strip.left {
            tabs.push(MARK_LEFT, dim);
            tabs.fill(tabs.width + strip.marker_gap);
        }
        for index in strip.range.clone() {
            if index > strip.range.start {
                tabs.fill(tabs.width + TAB_GAP);
            }
            if index == panel.current_page() {
                underline.fill(tabs.width);
                tabs.push(strip.active_name.as_ref(), accent);
                underline.push(
                    "▔".repeat(tabs.width - underline.width),
                    Style::default().fg(palette.accent),
                );
                tabs.push(strip.ordinal.as_str(), dim);
            } else {
                tabs.push(panel.sources()[index].provider.as_str(), dim);
            }
        }
        if strip.right {
            tabs.fill(tabs.width + strip.marker_gap);
            tabs.push(MARK_RIGHT, dim);
        }
    }
    let count = count_text(panel.models().len());
    let count_width = count.width();
    if tabs.width + GAP + count_width + PAD <= inner {
        tabs.fill(inner - PAD - count_width);
        tabs.push(count, dim);
    }

    vec![
        tabs.finish(inner, false, palette),
        underline.finish(inner, false, palette),
    ]
}

/// The model rows: label, data columns, the current badge; the cursor row
/// carries the selection band.
fn row_lines(
    panel: &ModelPanel,
    inner: usize,
    plan: &Columns,
    badge: usize,
    full: bool,
    palette: &ThemePalette,
) -> Vec<Line<'static>> {
    let dim = Style::default().fg(palette.dim);
    let text = Style::default().fg(palette.text);
    let models = panel.models();

    if models.is_empty() {
        let mut row = Row::new();
        row.push(" ".repeat(PAD), Style::default());
        row.push(elide_to_display_width(EMPTY_STATE, inner - 2 * PAD), dim);
        return vec![row.finish(inner, false, palette)];
    }

    let committed = panel.committed_at(panel.current_page());
    let cursor = panel.cursor();
    let mut lines = Vec::new();
    for index in window_range(cursor, models.len(), PANEL_WINDOW) {
        let detail = &models[index];
        let is_cursor = index == cursor;
        let mut row = Row::new();
        row.push(" ".repeat(PAD), Style::default());
        if is_cursor {
            row.push(
                "❯ ",
                Style::default()
                    .fg(palette.accent)
                    .add_modifier(Modifier::BOLD),
            );
        } else {
            row.push(" ".repeat(CURSOR_WIDTH), Style::default());
        }
        row.cell(
            detail.display_label(),
            if is_cursor {
                Style::default()
                    .fg(palette.accent)
                    .add_modifier(Modifier::BOLD)
            } else {
                text
            },
            plan.label,
            Align::Left,
        );
        // The columns are independent: a catalog may declare vision on models
        // that never declare a window.
        if plan.ctx > 0 {
            row.push(" ".repeat(GAP), Style::default());
            row.cell(&ctx_text(detail), dim, plan.ctx, Align::Right);
        }
        if plan.vision {
            row.push(" ".repeat(GAP), Style::default());
            row.cell(
                if detail.capabilities.vision {
                    VISION_TEXT
                } else {
                    ""
                },
                dim,
                VISION_WIDTH,
                Align::Left,
            );
        }
        row.push(" ".repeat(GAP), Style::default());
        if committed == Some(index) {
            row.push("●".to_string(), Style::default().fg(palette.success));
            if full {
                row.push(" current".to_string(), dim);
            }
        } else {
            row.push(" ".repeat(badge), Style::default());
        }
        lines.push(row.finish(inner, is_cursor, palette));
    }
    lines
}

/// The live detail line: `id …` (when it differs from the label) `· keep …`
/// `· <description>` — blank when nothing is declared.
fn detail_line(panel: &ModelPanel, inner: usize, palette: &ThemePalette) -> Line<'static> {
    let dim = Style::default().fg(palette.dim);
    let mut parts: Vec<String> = Vec::new();
    if let Some(detail) = panel.model_at(panel.cursor()) {
        if detail.id != detail.display_label() {
            parts.push(format!("id {}", detail.id));
        }
        if let Some(keep) = detail.keep_recent_tokens {
            parts.push(format!("keep {}", tokens_capacity(keep)));
        }
        if let Some(description) = detail
            .description
            .as_deref()
            .map(str::trim)
            .filter(|d| !d.is_empty())
        {
            parts.push(description.to_string());
        }
    }
    let mut row = Row::new();
    row.push(" ".repeat(PAD), Style::default());
    row.push(
        elide_to_display_width(&parts.join(" · "), inner - 2 * PAD),
        dim,
    );
    row.finish(inner, false, palette)
}

/// Keys on the left, position on the right.
///
/// When both cannot fit, the position is what survives (an abbreviated hint is
/// still a hint; a missing counter in a long list is lost orientation) — the
/// card's width maths reserves the zone, so this only happens on a cell too
/// narrow for the card it asked for.
fn footer_line(
    panel: &ModelPanel,
    inner: usize,
    hint: &str,
    palette: &ThemePalette,
) -> Line<'static> {
    let dim = Style::default().fg(palette.dim);
    let models = panel.models();
    let pos = if models.is_empty() {
        String::new()
    } else {
        format!("{} / {}", panel.cursor() + 1, models.len())
    };
    let fits = |hint: &str, pos: &str| PAD + hint.width() + GAP + pos.width() + PAD <= inner;
    let (hint, pos) = [
        (hint, pos.as_str()),
        (HINT_MIN, pos.as_str()),
        (hint, ""),
        (HINT_MIN, ""),
    ]
    .into_iter()
    .find(|(hint, pos)| fits(hint, pos))
    .unwrap_or((HINT_MIN, ""));
    let mut row = Row::new();
    row.push(" ".repeat(PAD), Style::default());
    row.push(hint.to_string(), dim);
    row.fill(inner - PAD - pos.width());
    if !pos.is_empty() {
        row.push(pos.to_string(), dim);
    }
    row.finish(inner, false, palette)
}

// ── Rail (too narrow for a border) ──────────────────────────────

/// Borderless degrade: title line, list, one hint line. No columns, no detail
/// line — the cursor, the badge and the labels are the same as the card's.
fn rail_lines(panel: &ModelPanel, avail: usize, palette: &ThemePalette) -> Vec<Line<'static>> {
    let dim = Style::default().fg(palette.dim);
    let accent = Style::default()
        .fg(palette.accent)
        .add_modifier(Modifier::BOLD);
    let text = Style::default().fg(palette.text);
    let success = Style::default().fg(palette.success);
    let models = panel.models();
    let mut lines = Vec::new();

    let mut head = Row::new();
    let count = count_text(models.len());
    let with_prefix = format!("Model · {}", panel.provider());
    let title = if with_prefix.width() + GAP + count.width() <= avail {
        with_prefix
    } else {
        panel.provider().to_string()
    };
    head.push(
        elide_to_display_width(&title, avail),
        text.add_modifier(Modifier::BOLD),
    );
    if head.width + GAP + count.width() <= avail {
        head.fill(avail - count.width());
        head.push(count, dim);
    }
    lines.push(head.finish_plain(avail));

    if models.is_empty() {
        lines.push(Line::from(Span::styled(
            elide_to_display_width("No models declared", avail),
            dim,
        )));
    }
    let committed = panel.committed_at(panel.current_page());
    let cursor = panel.cursor();
    for index in window_range(cursor, models.len(), PANEL_WINDOW) {
        let detail = &models[index];
        let is_cursor = index == cursor;
        let mut row = Row::new();
        // The narrowest cells show the label alone: first the cursor column goes, then the badge — each is dropped
        // while the label still has a column, because an overflowing row would wrap and break the tier's one promise.
        let marked = committed == Some(index);
        let marker_width = if avail >= CURSOR_WIDTH {
            CURSOR_WIDTH
        } else {
            0
        };
        // One column of label must survive beside the badge's two.
        let badge_width = if marked && avail > marker_width + GAP {
            GAP
        } else {
            0
        };
        if marker_width > 0 {
            row.push(
                if is_cursor { "❯ " } else { "  " },
                if is_cursor { accent } else { Style::default() },
            );
        }
        row.push(
            elide_to_display_width(
                detail.display_label(),
                avail.saturating_sub(marker_width + badge_width),
            ),
            if is_cursor { accent } else { text },
        );
        if badge_width > 0 {
            row.push(" ".to_string(), Style::default());
            row.push("●".to_string(), success);
        }
        lines.push(row.finish_plain(avail));
    }
    lines.push(Line::from(Span::styled(
        elide_to_display_width(HINT_MIN, avail),
        dim,
    )));
    lines.push(Line::from(""));
    lines
}

#[cfg(test)]
mod tests {
    use super::*;
    use wing_api_client::models::ModelCapabilities;
    use wing_api_client::models::ProviderModels;

    fn palette() -> ThemePalette {
        ThemePalette::default()
    }

    /// One model declaration; `None` fields stay undeclared (the wire's
    /// optional columns).
    fn model(
        name: &str,
        display: Option<&str>,
        ctx: Option<u64>,
        keep: Option<u64>,
        vision: bool,
    ) -> ModelDetail {
        ModelDetail {
            id: name.to_string(),
            name: name.to_string(),
            display_name: display.map(str::to_string),
            description: None,
            context_window_tokens: ctx,
            keep_recent_tokens: keep,
            capabilities: ModelCapabilities { vision },
        }
    }

    /// The catalog the design work used: three providers, one page with the
    /// full set of declarations, one with none, one with long call names.
    fn hero_sources() -> Vec<ProviderModels> {
        vec![
            ProviderModels {
                provider: "dashscope".into(),
                models: vec![
                    model("qwen3.8-max", None, None, None, false),
                    model("deepseek-v4.1-flash", None, None, None, false),
                ],
            },
            ProviderModels {
                provider: "MacMachine".into(),
                models: vec![
                    model(
                        "dfmodel",
                        Some("DeepSeek-Flash"),
                        Some(500_000),
                        Some(100_000),
                        true,
                    ),
                    model(
                        "gmodel",
                        Some("GLM-5.3"),
                        Some(500_000),
                        Some(100_000),
                        true,
                    ),
                    model(
                        "qmodel_38max",
                        Some("Qwen3.8-max"),
                        Some(500_000),
                        Some(100_000),
                        true,
                    ),
                    model(
                        "qfmodel",
                        Some("Qwen3.8-Flash"),
                        Some(500_000),
                        Some(100_000),
                        true,
                    ),
                ],
            },
            ProviderModels {
                provider: "magpie".into(),
                models: vec![
                    model(
                        "workbuddy-ai/deepseek-v4.1-flash",
                        None,
                        Some(500_000),
                        Some(100_000),
                        true,
                    ),
                    model("qoder/qfmodel", None, Some(500_000), Some(100_000), true),
                ],
            },
        ]
    }

    fn hero_panel() -> ModelPanel {
        ModelPanel::new(hero_sources(), Some("dfmodel"))
    }

    fn render(panel: &ModelPanel, width: u16) -> String {
        model_picker_lines(panel, width, &palette())
            .iter()
            .map(|line| line.to_string())
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// Display width of every rendered line, borders included.
    fn line_widths(panel: &ModelPanel, width: u16) -> Vec<usize> {
        model_picker_lines(panel, width, &palette())
            .iter()
            .map(|line| line.to_string().width())
            .collect()
    }

    /// Display column of `needle` inside `line` (byte offsets are wrong once
    /// box-drawing glyphs precede it).
    fn column_of(line: &str, needle: &str) -> usize {
        let byte = line.find(needle).expect("needle in line");
        line[..byte].width()
    }

    fn down(panel: &mut ModelPanel, times: usize) {
        for _ in 0..times {
            panel.handle_key(crossterm::event::KeyEvent::new(
                crossterm::event::KeyCode::Down,
                crossterm::event::KeyModifiers::NONE,
            ));
        }
    }

    fn right(panel: &mut ModelPanel, times: usize) {
        for _ in 0..times {
            panel.handle_key(crossterm::event::KeyEvent::new(
                crossterm::event::KeyCode::Right,
                crossterm::event::KeyModifiers::NONE,
            ));
        }
    }

    // ── The card ────────────────────────────────────────────────

    /// The design's hero frame, column-exact: title bar with the active
    /// model, underlined tabs, data columns, badge, detail line, footer.
    #[test]
    fn full_card_matches_the_design() {
        let out = render(&hero_panel(), 100);
        let expected = "\
╭─ Model ─────────────────────── ● DeepSeek-Flash · MacMachine ─╮
│                                                               │
│  dashscope    MacMachine    magpie                  4 models  │
│               ▔▔▔▔▔▔▔▔▔▔                                      │
│                                                               │
│  ❯ DeepSeek-Flash                    500k  vision  ● current  │
│    GLM-5.3                           500k  vision             │
│    Qwen3.8-max                       500k  vision             │
│    Qwen3.8-Flash                     500k  vision             │
│                                                               │
│  id dfmodel · keep 100k                                       │
│  ↑↓ move · ←→ provider · Enter apply · Esc close       1 / 4  │
╰───────────────────────────────────────────────────────────────╯
";
        assert_eq!(out, expected);
    }

    /// Moving the cursor moves the band and the detail line only; the `●
    /// current` badge stays on the session's model.
    #[test]
    fn cursor_moves_the_detail_line_not_the_mark() {
        let mut panel = hero_panel();
        down(&mut panel, 2);
        let out = render(&panel, 100);
        assert!(out.contains("❯ Qwen3.8-max"), "{out}");
        assert!(
            out.contains("    DeepSeek-Flash                    500k  vision  ● current"),
            "{out}"
        );
        assert!(
            out.contains("id qmodel_38max · keep 100k"),
            "detail follows the cursor: {out}"
        );
        assert!(out.contains("3 / 4"), "{out}");
    }

    /// Columns are catalog-wide: every provider page draws the same card, so
    /// switching tabs never moves the eye's landmarks.
    #[test]
    fn card_width_is_stable_across_providers() {
        // Page counts straddle the 9 → 10 digit boundary and the provider list
        // is long enough to scroll, so both the count slot and the `‹`/`›`
        // markers differ per page — the card must not care.
        let sources: Vec<ProviderModels> = (0..7)
            .map(|i| ProviderModels {
                provider: format!("provider-{i}"),
                models: (0..(7 + i))
                    .map(|m| model(&format!("m{m}"), None, Some(128_000), None, false))
                    .collect(),
            })
            .collect();
        let mut panel = ModelPanel::new(sources, None);
        let mut cards = Vec::new();
        for _ in 0..7 {
            let lines = line_widths(&panel, 120);
            let card = *lines.first().expect("title line");
            assert!(
                lines.iter().all(|w| *w == card || *w == 0),
                "every line of a card shares one width: {lines:?}"
            );
            cards.push(card);
            right(&mut panel, 1);
        }
        assert!(
            cards.windows(2).all(|pair| pair[0] == pair[1]),
            "card width must not move with the active tab: {cards:?}"
        );
    }

    /// Declared data renders in its column; undeclared cells stay blank (the
    /// column is catalog-wide, not row-local).
    #[test]
    fn data_columns_show_declarations_and_reserve_gaps() {
        let out = render(&hero_panel(), 100);
        assert!(out.contains("500k  vision"), "ctx + vision columns: {out}");
        let mut panel = hero_panel();
        panel.handle_key(crossterm::event::KeyEvent::new(
            crossterm::event::KeyCode::Left,
            crossterm::event::KeyModifiers::NONE,
        )); // dashscope: nothing declared anywhere on that page
        let out = render(&panel, 100);
        assert!(out.contains("❯ qwen3.8-max"), "{out}");
        assert!(
            !out.contains("vision"),
            "no declared capability, no vision column content: {out}"
        );
        assert!(
            out.contains("❯ qwen3.8-max"),
            "the catalog-wide columns stay reserved: {out}"
        );
    }

    /// A catalog declaring vision but no context windows keeps the vision
    /// column: it is its own column, not a suffix of ctx.
    #[test]
    fn vision_column_survives_without_any_window_declaration() {
        let sources = vec![ProviderModels {
            provider: "p".into(),
            models: vec![
                model("sees", Some("Sees-Images"), None, None, true),
                model("blind", Some("Text-Only"), None, None, false),
            ],
        }];
        let out = render(&ModelPanel::new(sources, Some("sees")), 100);
        let row = |label: &str| {
            out.lines()
                .find(|l| l.contains(label))
                .unwrap_or_else(|| panic!("{label} row missing: {out}"))
        };
        // The cursor row ends with the reserved badge column; the text-only
        // row keeps the same columns (both lines are card-wide).
        assert!(
            row("❯ Sees-Images").ends_with("vision  ● current  │"),
            "{out}"
        );
        assert!(!row("Text-Only").contains("vision"), "{out}");
        assert!(!row("Text-Only").contains('●'), "{out}");
        let widths: Vec<usize> = out.lines().map(|l| l.width()).collect();
        assert!(
            widths.iter().all(|w| *w == widths[0] || *w == 0),
            "{widths:?}"
        );
    }

    /// The ctx notation drops a whole-unit fraction and keeps one digit
    /// otherwise: `1M` / `1.5M` / `131.1k` / `500k` / `999`.
    #[test]
    fn the_capacity_notation_is_compact() {
        assert_eq!(tokens_capacity(999), "999");
        assert_eq!(tokens_capacity(1_000), "1k");
        assert_eq!(tokens_capacity(128_000), "128k");
        assert_eq!(tokens_capacity(131_072), "131.1k");
        assert_eq!(tokens_capacity(500_000), "500k");
        assert_eq!(tokens_capacity(1_000_000), "1M");
        assert_eq!(tokens_capacity(1_048_576), "1M");
        assert_eq!(tokens_capacity(1_500_000), "1.5M");
        // Rounding must not push a reading into the next scale's digits.
        assert_eq!(tokens_capacity(999_950), "1M");
        assert_eq!(tokens_capacity(999_999), "1M");
        assert_eq!(tokens_capacity(999_999_999), "1B");
        assert_eq!(tokens_capacity(999), "999");
    }

    /// A label wider than its column clips with `…` and never pushes the data
    /// columns around.
    #[test]
    fn long_labels_clip_without_moving_the_columns() {
        let sources = vec![ProviderModels {
            provider: "magpie".into(),
            models: vec![model(
                "workbuddy-ai/a-very-long-model-name-indeed",
                None,
                Some(500_000),
                Some(100_000),
                true,
            )],
        }];
        let panel = ModelPanel::new(sources, None);
        let out = render(&panel, 60);
        assert!(out.contains("…"), "{out}");
        assert!(out.contains("500k"), "data column kept: {out}");
        assert!(!out.contains("a-very-long-model-name-indeed"), "{out}");
    }

    /// The live detail line reads the highlighted row: the declared id only
    /// when it differs from the label, plus the compaction reserve and the
    /// description when declared.
    #[test]
    fn detail_line_reads_id_keep_and_description() {
        let sources = vec![ProviderModels {
            provider: "p".into(),
            models: vec![
                ModelDetail {
                    description: Some("Fast and cheap".into()),
                    ..model(
                        "ds-flash",
                        Some("DeepSeek-Flash"),
                        Some(500_000),
                        Some(100_000),
                        true,
                    )
                },
                // id == label: no `id` prefix to repeat, keep undeclared.
                model("plain", None, None, None, false),
            ],
        }];
        let mut panel = ModelPanel::new(sources, None);
        let out = render(&panel, 100);
        assert!(
            out.contains("id ds-flash · keep 100k · Fast and cheap"),
            "{out}"
        );
        down(&mut panel, 1);
        let out = render(&panel, 100);
        assert!(
            !out.contains("id plain") && !out.contains("keep"),
            "nothing declared reads as a blank detail line: {out}"
        );
        assert!(out.contains("❯ plain"), "{out}");
    }

    /// A session without a resolved model id (identify miss): no title
    /// status, no badge — the card never invents a model.
    #[test]
    fn unmarked_catalog_has_no_status_and_no_badge() {
        let panel = ModelPanel::new(hero_sources(), None);
        let out = render(&panel, 100);
        assert!(!out.contains("current"), "{out}");
        assert!(!out.contains('●'), "{out}");
        assert!(
            out.starts_with("╭─ Model ─"),
            "the title keeps its plain border: {out}"
        );
    }

    // ── Window / overflow ───────────────────────────────────────

    /// More than [`PANEL_WINDOW`] models: five rows around the cursor and the
    /// position counter.
    #[test]
    fn long_pages_window_five_rows_and_report_the_position() {
        let models: Vec<ModelDetail> = (0..8)
            .map(|i| model(&format!("m{i}"), None, None, None, false))
            .collect();
        let panel = {
            let mut panel = ModelPanel::new(
                vec![ProviderModels {
                    provider: "p".into(),
                    models,
                }],
                None,
            );
            down(&mut panel, 6);
            panel
        };
        let out = render(&panel, 100);
        assert!(out.contains("❯ m6"), "{out}");
        assert!(out.contains("7 / 8"), "{out}");
        for hidden in ["m0", "m1"] {
            assert!(!out.contains(hidden), "{hidden} above the window: {out}");
        }
        assert!(!out.contains("m8"), "{out}");
    }

    /// More than [`PANEL_WINDOW`] providers: the strip scrolls around the
    /// active tab and marks both edges, the underline follows it.
    #[test]
    fn long_provider_strips_mark_their_overflow() {
        let sources: Vec<ProviderModels> = (0..7)
            .map(|i| ProviderModels {
                provider: format!("p{i}"),
                models: vec![model("m", None, None, None, false)],
            })
            .collect();
        let mut panel = ModelPanel::new(sources, None);
        right(&mut panel, 5);
        let out = render(&panel, 100);
        assert!(out.contains("‹    p2    p3    p4    p5    p6"), "{out}");
        assert!(!out.contains("p0") && !out.contains("p1"), "{out}");
        assert!(!out.contains('›'), "p6 is the last provider: {out}");
        // The underline sits under the active label (p5), not under its slot.
        let tabs = out.lines().find(|l| l.contains("p2")).unwrap();
        let underline = out.lines().find(|l| l.contains('▔')).unwrap();
        assert_eq!(
            column_of(underline, "▔"),
            column_of(tabs, "p5"),
            "underline under the active tab: {out}"
        );
    }

    fn provider_panel(names: &[String], current: usize) -> ModelPanel {
        let sources = names
            .iter()
            .enumerate()
            .map(|(index, provider)| ProviderModels {
                provider: provider.clone(),
                models: if index == 6 {
                    Vec::new()
                } else {
                    vec![model(
                        &format!("id{index}"),
                        Some("Ultra"),
                        None,
                        None,
                        false,
                    )]
                },
            })
            .collect();
        ModelPanel::new(sources, Some(&format!("id{current}")))
    }

    #[test]
    fn the_active_window_shrinks_at_display_column_boundaries() {
        let names: Vec<_> = (0..5).map(|index| format!("p{index}")).collect();
        let panel = provider_panel(&names, 2);
        for (budget, expected) in [(26, 0..5), (25, 0..4), (24, 0..4), (21, 0..4), (20, 1..4)] {
            let strip = tab_strip(&panel, budget).unwrap();
            assert_eq!(strip.range, expected);
            assert_eq!(strip.left, expected.start != 0);
            assert_eq!(strip.right, expected.end != names.len());
        }
    }

    #[test]
    fn narrowing_marker_gaps_preserves_more_neighbors_and_a_centered_tab() {
        let names: Vec<_> = (0..5)
            .map(|index| format!("endpoint-region-0{index}"))
            .collect();
        let panel = provider_panel(&names, 2);
        for (budget, expected) in [
            (44, "‹ endpoint-region-01    endpoint-region-02 ›"),
            (
                70,
                "‹   endpoint-region-01    endpoint-region-02    endpoint-region-03   ›",
            ),
        ] {
            let lines = tab_rows(&panel, budget + 2 * PAD, &palette());
            let tabs = lines[0].to_string();
            let underline = lines[1].to_string();
            assert_eq!(tabs, format!("│  {expected}  │"));
            assert_eq!(column_of(&tabs, &names[2]), column_of(&underline, "▔"));
            assert_eq!(underline.matches('▔').count(), 18);
        }
    }

    #[test]
    fn the_full_name_keeps_priority_over_overflow_markers() {
        let names = ["first".into(), "界".repeat(17), "last".into()];
        let panel = provider_panel(&names, 1);
        for (budget, left, right) in [(34, false, false), (35, true, false), (36, true, true)] {
            let lines = tab_rows(&panel, budget + 2 * PAD, &palette());
            let tabs = lines[0].to_string();
            let underline = lines[1].to_string();
            assert_eq!(tabs.contains(MARK_LEFT), left, "{tabs}");
            assert_eq!(tabs.contains(MARK_RIGHT), right, "{tabs}");
            assert_eq!(tabs.width(), budget + 2 * PAD + 2, "{tabs}");
            assert_eq!(column_of(&tabs, &names[1]), column_of(&underline, "▔"));
            assert_eq!(underline.matches('▔').count(), 34, "{underline}");
        }
    }

    #[test]
    fn full_names_distinguish_pages_even_without_overflow_markers_or_a_border() {
        let names = [
            format!("{}a", "x".repeat(33)),
            format!("{}b", "x".repeat(33)),
        ];
        for (page, name) in names.iter().enumerate() {
            let panel = provider_panel(&names, page);
            let card = render(&panel, 42);
            let tabs = card.lines().nth(2).unwrap();
            assert_eq!(tabs, format!("│  {name}  │"));
            let rail = render(&panel, 41);
            assert!(rail.lines().next().unwrap().contains(name), "{rail}");
        }
    }

    #[test]
    fn bordered_cards_show_one_underlined_provider_across_widths_and_pages() {
        let names = [
            vec!["single".into()],
            (0..5)
                .map(|index| format!("endpoint-region-0{index}"))
                .collect(),
            (0..7)
                .map(|index| format!("{}-{index}", "common-prefix-".repeat(10)))
                .collect(),
            [
                vec!["a".repeat(100)],
                (1..7).map(|index| format!("p{index}")).collect(),
            ]
            .concat(),
            Vec::new(),
        ];
        for names in names {
            for start in [0, names.len() / 2, names.len().saturating_sub(2)] {
                let mut panel = provider_panel(&names, start);
                for _ in 0..names.len().max(1) {
                    let current = panel.current_page();
                    for width in 1..=128 {
                        let lines = model_picker_lines(&panel, width, &palette());
                        assert!(lines.iter().all(|line| line.width() <= width as usize));
                        if usize::from(width) < RAIL_MAX_WIDTH {
                            assert!(!lines.iter().any(|line| line.to_string().contains('▔')));
                            continue;
                        }
                        let tabs = &lines[2];
                        let underline = lines[3].to_string();
                        let active: Vec<_> = tabs
                            .spans
                            .iter()
                            .filter(|span| span.style.add_modifier.contains(Modifier::BOLD))
                            .collect();
                        let Some(name) = names.get(current) else {
                            assert!(active.is_empty() && !underline.contains('▔'));
                            continue;
                        };
                        assert_eq!(active.len(), 1, "width {width}, page {current} {tabs}");
                        let active = active[0].content.as_ref();
                        let tabs = tabs.to_string();
                        let budget = tabs.width() - 2 - 2 * PAD;
                        if name.width() <= budget {
                            assert_eq!(active, name, "width {width}, page {current}");
                        } else {
                            assert!(active.ends_with('…'), "{tabs}");
                            assert!(
                                tabs.contains(&format!(" {}/{}", current + 1, names.len())),
                                "{tabs}"
                            );
                        }
                        assert_eq!(column_of(&tabs, active), column_of(&underline, "▔"));
                        assert_eq!(
                            underline.matches('▔').count(),
                            active.width(),
                            "{underline}"
                        );
                        let visible: Vec<_> = names
                            .iter()
                            .enumerate()
                            .filter_map(|(index, name)| {
                                (index == current || tabs.contains(name)).then_some(index)
                            })
                            .collect();
                        if name.width() + 2 * (MARKER_WIDTH + TAB_GAP) <= budget
                            || name.width() > budget
                        {
                            assert_eq!(tabs.contains(MARK_LEFT), visible[0] > 0, "{tabs}");
                            assert_eq!(
                                tabs.contains(MARK_RIGHT),
                                visible.last() != Some(&(names.len() - 1)),
                                "{tabs}"
                            );
                        }
                        assert!(
                            lines
                                .iter()
                                .filter(|line| line.width() > 0)
                                .all(|line| line.width() == tabs.width())
                        );
                    }
                    right(&mut panel, 1);
                }
            }
        }
    }

    /// Every line fits the cell at every width — a wrapped border would be a
    /// rendering bug, not a degrade. Sweeps the whole ladder (rail included),
    /// both title branches, a provider name wider than the cell and a catalog
    /// big enough to widen the count / position slots.
    #[test]
    fn every_line_fits_the_cell_at_every_width() {
        let long_provider = vec![ProviderModels {
            provider: "provider-with-a-very-long-name".into(),
            models: vec![model("m", None, Some(500_000), Some(100_000), true)],
        }];
        let big: Vec<ModelDetail> = (0..150)
            .map(|i| {
                model(
                    &format!("m{i}"),
                    None,
                    Some(128_000 * (i + 1)),
                    None,
                    i % 3 == 0,
                )
            })
            .collect();
        let catalogs: Vec<Vec<ProviderModels>> = vec![
            hero_sources(),
            long_provider,
            (0..7)
                .map(|i| ProviderModels {
                    provider: format!("provider-{i}"),
                    models: (0..(9 + i))
                        .map(|m| model(&format!("m{m}"), None, None, None, false))
                        .collect(),
                })
                .collect(),
            vec![ProviderModels {
                provider: "big".into(),
                models: big,
            }],
        ];
        for sources in catalogs {
            for current in [None, Some("m3")] {
                let mut panel = ModelPanel::new(sources.clone(), current);
                for width in 1..=128u16 {
                    let widths = line_widths(&panel, width);
                    let card = widths.first().copied().unwrap_or_default();
                    let rail = width < RAIL_MAX_WIDTH as u16;
                    for (i, w) in widths.iter().enumerate() {
                        assert!(
                            *w <= width as usize,
                            "line {i} is {w} wide in a {width}-column cell: {widths:?}"
                        );
                        if *w > 0 && !rail {
                            assert_eq!(*w, card, "line {i} breaks the card's width: {widths:?}");
                        }
                    }
                    // Walk the cursor through the page: the window, the
                    // position counter and the detail line all move with it.
                    down(&mut panel, 1);
                }
            }
        }
    }

    // ── Degradation ladder ──────────────────────────────────────

    /// Compact tier: the detail line and the `current` word go, the data
    /// columns and the bare `●` stay.
    #[test]
    fn compact_tier_drops_the_detail_line() {
        let out = render(&hero_panel(), 56);
        assert!(out.contains("❯ DeepSeek-Flash"), "{out}");
        assert!(out.contains("●") && !out.contains("current"), "{out}");
        assert!(!out.contains("id dfmodel"), "{out}");
        assert!(out.contains("500k"), "columns survive: {out}");
        assert!(out.contains("1 / 4"), "{out}");
    }

    /// Rail tier: no border at all, but the list, the cursor and the badge
    /// stay legible.
    #[test]
    fn rail_tier_drops_the_border() {
        let out = render(&hero_panel(), 34);
        assert!(
            !out.contains('╭') && !out.contains('│') && !out.contains('╰'),
            "{out}"
        );
        assert!(out.starts_with("Model · MacMachine"), "{out}");
        assert!(out.contains("❯ DeepSeek-Flash ●"), "{out}");
        assert!(out.contains("↑↓ · Enter · Esc"), "{out}");
    }

    /// A catalog big enough to widen the counter (`100 / 150` is 9 columns)
    /// must widen the card, not lose the counter: orientation in a long list
    /// is the whole point of it.
    #[test]
    fn position_counter_survives_a_big_catalog() {
        let models: Vec<ModelDetail> = (0..150)
            .map(|i| model(&format!("m{i}"), None, None, None, false))
            .collect();
        let mut panel = ModelPanel::new(
            vec![ProviderModels {
                provider: "big".into(),
                models,
            }],
            None,
        );
        down(&mut panel, 99);
        let out = render(&panel, 72);
        assert!(out.contains("100 / 150"), "{out}");
        assert!(out.contains("❯ m99"), "{out}");
    }

    /// An empty provider page keeps the card's shape and explains itself
    /// instead of showing a bare `(no models)`.
    #[test]
    fn empty_provider_renders_the_empty_state() {
        let sources = vec![
            ProviderModels {
                provider: "full".into(),
                models: vec![model("m", None, None, None, false)],
            },
            ProviderModels {
                provider: "empty".into(),
                models: vec![],
            },
        ];
        let mut panel = ModelPanel::new(sources, None);
        right(&mut panel, 1);
        let out = render(&panel, 100);
        assert!(
            out.contains("No models declared for this provider"),
            "{out}"
        );
        assert!(out.contains("0 models"), "{out}");
        assert!(
            !out.contains(" / "),
            "no cursor position without rows: {out}"
        );
    }

    /// A catalog with nothing in it still renders a card (the app refuses to
    /// open the panel with an empty fetch, but the cell never panics).
    #[test]
    fn empty_catalog_renders_an_empty_card() {
        let panel = ModelPanel::new(vec![], None);
        let out = render(&panel, 100);
        assert!(
            out.contains("No models declared for this provider"),
            "{out}"
        );
        assert!(out.contains("0 models"), "{out}");
        assert!(!out.contains('●'), "{out}");
    }

    /// The count reads naturally for a single model.
    #[test]
    fn single_model_page_uses_the_singular() {
        let sources = vec![ProviderModels {
            provider: "p".into(),
            models: vec![model("only", None, None, None, false)],
        }];
        let out = render(&ModelPanel::new(sources, None), 100);
        assert!(
            out.contains("1 model ") || out.contains("1 model│"),
            "{out}"
        );
        assert!(!out.contains("1 models"), "{out}");
    }
}
