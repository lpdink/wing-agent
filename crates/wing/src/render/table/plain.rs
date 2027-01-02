//! Plain-text table renderer for the CLI (`wing ps` / `wing tools`).
//!
//! Same skin and width engine as the TUI markdown tables ([`super`]), so the
//! two frontends read as one product. Two deliberate differences:
//!
//! - cells **truncate** here (a terminal row is a hard constraint, not a
//!   wrapping surface; markdown tables word-wrap instead), and
//! - every measurement is display columns via `unicode-width`, because a CJK
//!   cell must not shift its column (the reason the old hand-padded tables
//!   went ragged).
//!
//! Two shapes, one width engine: the framed grid (a bordered table's lines are
//! all the same display width) and the borderless one a session's shell gets
//! (header + data rows, two spaces between columns, no trailing padding). ANSI
//! colour is emitted only when the caller asks for it (the caller decides
//! TTY / `NO_COLOR`), and the escapes never count towards the measured width.

use ratatui::style::Style;
use unicode_width::UnicodeWidthStr;

use super::ColumnKind;
use super::ColumnMetrics;
use super::MIN_COLUMN_WIDTH;
use super::RuleGlyphs;
use super::TableSkin;
use super::compute_column_widths;
use super::frame_overhead;
use super::longest_token_width;
use super::split_str_by_width;

/// One column of a plain table: header text plus its width policy.
pub struct PlainColumn {
    pub header: String,
    /// Shrink priority / floor class (see [`super::compute_column_widths`]).
    pub kind: ColumnKind,
    /// Natural width ceiling — keeps a wide terminal from stretching one
    /// column across the whole screen.
    pub max_width: Option<usize>,
    /// Never shrink below the natural width: for values whose full text *is*
    /// the point (a session id that gets copied and matched exactly). A
    /// too-narrow terminal makes the table overflow rather than truncate such
    /// a column (see [`super::ColumnMetrics::min_width`]).
    pub keep_natural: bool,
}

impl PlainColumn {
    pub fn new(header: impl Into<String>, kind: ColumnKind) -> Self {
        Self {
            header: header.into(),
            kind,
            max_width: None,
            keep_natural: false,
        }
    }

    /// A column with a natural-width ceiling.
    pub fn capped(header: impl Into<String>, kind: ColumnKind, max_width: usize) -> Self {
        Self {
            max_width: Some(max_width),
            ..Self::new(header, kind)
        }
    }

    /// A column that keeps its full natural width (no truncation ever).
    pub fn keep_natural(header: impl Into<String>, kind: ColumnKind) -> Self {
        Self {
            keep_natural: true,
            ..Self::new(header, kind)
        }
    }
}

/// One cell: text plus optional ink (`None` = the terminal default ink).
pub struct PlainCell {
    pub text: String,
    pub style: Option<Style>,
}

impl PlainCell {
    pub fn plain(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            style: None,
        }
    }

    pub fn styled(text: impl Into<String>, style: Style) -> Self {
        Self {
            text: text.into(),
            style: Some(style),
        }
    }
}

/// A whole table to render.
pub struct PlainTable {
    pub columns: Vec<PlainColumn>,
    pub rows: Vec<Vec<PlainCell>>,
}

/// Render options: the available width, whether ANSI colour may be emitted,
/// whether the table is drawn as a grid, and the two chrome inks (the
/// frame/grid and the header text).
pub struct PlainOpts {
    pub width: usize,
    pub color: bool,
    /// `true` = the box-drawing grid (a human's table). `false` = the
    /// borderless shape a session's shell gets: header row, data rows,
    /// columns separated by two spaces (an agent reads the values; the grid
    /// is noise it cannot use). Column widths are allocated the same way
    /// either way — only the chrome goes away.
    pub framed: bool,
    pub frame: Style,
    pub header: Style,
}

/// Render `table` as plain-text lines (no trailing newline).
///
/// A bordered table's lines all share one display width (ANSI escapes
/// excluded) so a caller can print them back to back; a borderless one has no
/// trailing padding (its last column ends the line).
pub fn render(table: &PlainTable, opts: &PlainOpts) -> Vec<String> {
    let col_count = table.columns.len();
    if col_count == 0 {
        return Vec::new();
    }

    // Natural widths: the widest of header and cells, capped per column.
    let metrics: Vec<ColumnMetrics> = table
        .columns
        .iter()
        .enumerate()
        .map(|(i, column)| {
            let mut max_width = UnicodeWidthStr::width(column.header.as_str());
            let mut body_token_width = 0usize;
            for row in &table.rows {
                let text = row.get(i).map(|c| c.text.as_str()).unwrap_or("");
                max_width = max_width.max(UnicodeWidthStr::width(text));
                body_token_width = body_token_width.max(longest_token_width(text));
            }
            if let Some(cap) = column.max_width {
                max_width = max_width.min(cap);
            }
            ColumnMetrics {
                max_width,
                header_token_width: longest_token_width(&column.header),
                body_token_width,
                min_width: if column.keep_natural {
                    max_width
                } else {
                    MIN_COLUMN_WIDTH
                },
                kind: column.kind,
            }
        })
        .collect();

    let content_budget = Some(opts.width.saturating_sub(if opts.framed {
        frame_overhead(col_count)
    } else {
        borderless_overhead(col_count)
    }));
    let widths = compute_column_widths(&metrics, content_budget);

    if opts.framed {
        return framed_lines(table, &widths, opts);
    }
    borderless_lines(table, &widths, opts)
}

/// Fixed width cost of a borderless table: two separating spaces between
/// adjacent columns, nothing around the edges.
pub fn borderless_overhead(col_count: usize) -> usize {
    col_count.saturating_sub(1) * 2
}

/// The grid shape: rules around and between the rows.
fn framed_lines(table: &PlainTable, widths: &[usize], opts: &PlainOpts) -> Vec<String> {
    let col_count = widths.len();
    let skin = TableSkin::framed();
    let mut outer_v = None;
    let mut inner_v = None;
    let mut body_sep = None;
    let mut lines = Vec::with_capacity(table.rows.len() * 2 + 3);
    lines.push(rule_line(&skin.top, widths, opts));
    lines.push(header_line(table, widths, opts, &skin));
    lines.push(rule_line(&skin.header_sep, widths, opts));
    for (row_idx, row) in table.rows.iter().enumerate() {
        let outer_v =
            outer_v.get_or_insert_with(|| paint(opts.frame, &skin.outer_v.to_string(), opts.color));
        let inner_v =
            inner_v.get_or_insert_with(|| paint(opts.frame, &skin.inner_v.to_string(), opts.color));
        lines.push(body_line(row, col_count, widths, opts, outer_v, inner_v));
        if row_idx + 1 < table.rows.len() {
            let separator = body_sep.get_or_insert_with(|| rule_line(&skin.body_sep, widths, opts));
            lines.push(separator.clone());
        }
    }
    lines.push(rule_line(&skin.bottom, widths, opts));
    lines
}

/// The borderless shape: the header row, then one line per data row. Cells are
/// padded to their column width (so the columns line up) with two spaces in
/// between; the line ends with the last cell's value, no trailing blanks.
fn borderless_lines(table: &PlainTable, widths: &[usize], opts: &PlainOpts) -> Vec<String> {
    let mut lines = Vec::with_capacity(table.rows.len() + 1);
    lines.push(borderless_line(
        table
            .columns
            .iter()
            .map(|column| (column.header.as_str(), opts.header)),
        widths,
        opts.color,
    ));
    for row in &table.rows {
        lines.push(borderless_line(
            (0..widths.len()).map(|i| {
                row.get(i).map_or(("", Style::default()), |cell| {
                    (cell.text.as_str(), cell.style.unwrap_or_default())
                })
            }),
            widths,
            opts.color,
        ));
    }
    lines
}

/// One borderless line: `cells` is read in column order, one `(text, ink)` per
/// column; every cell but the last is padded out to its column width.
fn borderless_line<'a>(
    cells: impl Iterator<Item = (&'a str, Style)>,
    widths: &[usize],
    color: bool,
) -> String {
    let mut out = String::new();
    let mut cells = cells;
    for (i, &width) in widths.iter().enumerate() {
        let (text, style) = cells.next().unwrap_or_default();
        let text = fit_truncate(text, width);
        // 分隔符只在「这一格之后还有内容」时才有意义：末列为空时补上两空格就变成
        // 行尾空白，而这一形状承诺「最后一列结束即行尾」。
        if i > 0 && !out.is_empty() {
            out.push_str("  ");
        }
        out.push_str(&paint(style, &text, color));
        if i + 1 < widths.len() {
            let pad = width.saturating_sub(UnicodeWidthStr::width(text.as_str()));
            out.push_str(&" ".repeat(pad));
        }
    }
    out.trim_end().to_string()
}

/// One horizontal rule spanning every column.
fn rule_line(glyphs: &RuleGlyphs, widths: &[usize], opts: &PlainOpts) -> String {
    let mut out = String::new();
    out.push_str(&paint(opts.frame, &glyphs.left.to_string(), opts.color));
    let fill = glyphs.fill.to_string();
    for (i, &w) in widths.iter().enumerate() {
        out.push_str(&paint(opts.frame, &fill.repeat(w + 2), opts.color));
        if i + 1 < widths.len() {
            out.push_str(&paint(opts.frame, &glyphs.junction.to_string(), opts.color));
        }
    }
    out.push_str(&paint(opts.frame, &glyphs.right.to_string(), opts.color));
    out
}

/// The header row: every cell in the header ink.
fn header_line(table: &PlainTable, widths: &[usize], opts: &PlainOpts, skin: &TableSkin) -> String {
    let mut out = String::new();
    out.push_str(&paint(opts.frame, &skin.outer_v.to_string(), opts.color));
    for (i, column) in table.columns.iter().enumerate() {
        let text = fit_truncate(&column.header, widths[i]);
        out.push_str(&cell_text(&text, widths[i], opts.header, opts.color));
        if i + 1 < table.columns.len() {
            out.push_str(&paint(opts.frame, &skin.header_v.to_string(), opts.color));
        }
    }
    out.push_str(&paint(opts.frame, &skin.outer_v.to_string(), opts.color));
    out
}

/// A body row: per-cell ink, cells truncated to their column width.
/// `outer_v` and `inner_v` must come from this table's `opts` and `skin`.
fn body_line(
    row: &[PlainCell],
    col_count: usize,
    widths: &[usize],
    opts: &PlainOpts,
    outer_v: &str,
    inner_v: &str,
) -> String {
    let mut out = String::new();
    out.push_str(outer_v);
    for (i, &width) in widths.iter().enumerate().take(col_count) {
        match row.get(i) {
            Some(cell) => {
                let text = fit_truncate(&cell.text, width);
                out.push_str(&cell_text(
                    &text,
                    width,
                    cell.style.unwrap_or_default(),
                    opts.color,
                ));
            }
            None => out.push_str(&cell_text("", width, Style::new(), opts.color)),
        }
        if i + 1 < col_count {
            out.push_str(inner_v);
        }
    }
    out.push_str(outer_v);
    out
}

/// One cell: one padding column, the (already truncated) text painted with
/// `style`, trailing padding up to the column width, one padding column.
/// Padding sits outside the ANSI span — the terminal shows the same grid
/// either way.
fn cell_text(text: &str, width: usize, style: Style, color: bool) -> String {
    let pad = width.saturating_sub(UnicodeWidthStr::width(text));
    let mut out = String::with_capacity(width + 2);
    out.push(' ');
    out.push_str(&paint(style, text, color));
    out.push_str(&" ".repeat(pad));
    out.push(' ');
    out
}

/// Truncate `text` to at most `width` display columns, marking the cut with an
/// ellipsis. A text that already fits is returned as-is.
fn fit_truncate(text: &str, width: usize) -> String {
    if UnicodeWidthStr::width(text) <= width {
        return text.to_string();
    }
    if width == 0 {
        return String::new();
    }
    let (head, _) = split_str_by_width(text, width - 1);
    format!("{head}…")
}

/// ANSI-wrapped `text` when colour is on, the bare text otherwise. The escape
/// maths itself lives in [`crate::render::ansi`] (the crate's single encoder).
pub(crate) fn paint(style: Style, text: &str, color: bool) -> String {
    if color {
        crate::render::ansi::paint(style, text)
    } else {
        text.to_string()
    }
}

// ============================================================
// Tests
// ============================================================

#[cfg(test)]
mod tests {
    use super::*;
    use crate::render::test_support::strip_ansi;
    use ratatui::style::Color;

    fn opts(width: usize, color: bool) -> PlainOpts {
        PlainOpts {
            width,
            color,
            framed: true,
            frame: Style::new().fg(Color::Rgb(0x5b, 0x64, 0x78)),
            header: Style::new().fg(Color::White).bold(),
        }
    }

    /// The shape a session's shell gets: same columns, no grid.
    fn flat_opts(width: usize, color: bool) -> PlainOpts {
        PlainOpts {
            framed: false,
            ..opts(width, color)
        }
    }

    fn table(columns: Vec<PlainColumn>, rows: Vec<Vec<&str>>) -> PlainTable {
        PlainTable {
            columns,
            rows: rows
                .into_iter()
                .map(|row| row.into_iter().map(PlainCell::plain).collect())
                .collect(),
        }
    }

    fn cols() -> Vec<PlainColumn> {
        vec![
            PlainColumn::new("A", ColumnKind::Compact),
            PlainColumn::new("B", ColumnKind::Compact),
        ]
    }

    #[test]
    fn renders_the_framed_grid() {
        let t = table(cols(), vec![vec!["1", "2"], vec!["3", "4"]]);
        let lines = render(&t, &opts(80, false));
        assert_eq!(
            lines,
            [
                "┏━━━━━┳━━━━━┓",
                "┃ A   ┃ B   ┃",
                "┣━━━━━╇━━━━━┫",
                "┃ 1   │ 2   ┃",
                "┠─────┼─────┨",
                "┃ 3   │ 4   ┃",
                "┗━━━━━┷━━━━━┛",
            ]
        );
    }

    #[test]
    fn truncates_by_display_width_not_chars() {
        // 6 CJK chars = 12 columns; a width-10 terminal leaves a 6-column
        // content budget → keep 5 display columns + `…` (3 CJK chars would
        // overflow: 2×3 = 6 > 5).
        let t = table(
            vec![PlainColumn::new("列", ColumnKind::Narrative)],
            vec![vec!["一二三四五六"]],
        );
        let lines = render(&t, &opts(10, false));
        assert!(lines[3].contains("一二…"), "{:?}", lines[3]);
        // Display width is the same as the ruler lines.
        assert_eq!(UnicodeWidthStr::width(lines[3].as_str()), 10);
        assert_eq!(UnicodeWidthStr::width(lines[0].as_str()), 10);
    }

    #[test]
    fn truncation_keeps_the_ellipsis_inside_the_width() {
        assert_eq!(fit_truncate("abcdef", 4), "abc…");
        assert_eq!(fit_truncate("abcdef", 6), "abcdef");
        assert_eq!(fit_truncate("中文字", 2), "…");
        assert_eq!(fit_truncate("hello", 0), "");
    }

    #[test]
    fn narrow_width_shrinks_the_narrative_column_first() {
        let t = table(
            vec![
                PlainColumn::new("ID", ColumnKind::Compact),
                PlainColumn::new("NAME", ColumnKind::Narrative),
            ],
            vec![vec!["abcdefgh", "a fairly long descriptive name goes here"]],
        );
        let lines = render(&t, &opts(30, false));
        // Still a closed grid at 30 columns.
        assert!(
            UnicodeWidthStr::width(lines[0].as_str()) <= 30,
            "{:?}",
            lines[0]
        );
        let widths: Vec<usize> = lines
            .iter()
            .map(|l| UnicodeWidthStr::width(l.as_str()))
            .collect();
        assert!(widths.windows(2).all(|w| w[0] == w[1]), "{widths:?}");
    }

    #[test]
    fn max_width_caps_the_natural_width() {
        let long = "x".repeat(100);
        let t = table(
            vec![PlainColumn::capped("NAME", ColumnKind::Narrative, 20)],
            vec![vec![long.as_str()]],
        );
        let lines = render(&t, &opts(300, false));
        // Cap 20 + frame 4 = 24, not 104 even on a very wide terminal.
        assert_eq!(UnicodeWidthStr::width(lines[0].as_str()), 24);
    }

    /// `keep_natural` 列（会话 id）在窄预算下保持完整：收缩只发生在其它列。
    #[test]
    fn keep_natural_column_survives_a_narrow_budget() {
        let t = PlainTable {
            columns: vec![
                PlainColumn::keep_natural("SESSION ID", ColumnKind::Compact),
                PlainColumn::capped("NAME", ColumnKind::Narrative, 80),
            ],
            rows: vec![vec![
                PlainCell::plain("20261009-210702-217d85f2"),
                PlainCell::plain("我们前端的表格渲染虽然不错吧 但是其实我更喜欢包裹起来的感觉"),
            ]],
        };
        let lines = render(&t, &opts(80, false));
        assert!(
            lines[3].contains("20261009-210702-217d85f2"),
            "id 不能被截断：{:?}",
            lines[3]
        );
        let widths: Vec<usize> = lines
            .iter()
            .map(|l| UnicodeWidthStr::width(l.as_str()))
            .collect();
        assert!(widths.iter().all(|w| *w == widths[0]), "{widths:?}");
        assert!(widths[0] <= 80, "{widths:?}");
    }

    #[test]
    fn color_wraps_cells_and_frame_in_ansi() {
        let t = table(cols(), vec![vec!["1", "2"]]);
        let plain = render(&t, &opts(80, false));
        let colored = render(&t, &opts(80, true));
        // Same visible width once the escapes are stripped.
        for (p, c) in plain.iter().zip(&colored) {
            assert_eq!(strip_ansi(c), *p);
        }
        assert!(colored[0].contains("\u{1b}[38;2;91;100;120m"), "frame ink");
        assert!(
            colored[1].contains("\u{1b}[97;1m"),
            "header carries fg + bold: {:?}",
            colored[1]
        );
    }

    #[test]
    fn colored_multi_row_output_matches_plain_output() {
        let t = PlainTable {
            columns: cols(),
            rows: vec![
                vec![PlainCell::plain("一🙂"), PlainCell::plain("e\u{301}")],
                vec![PlainCell::plain("最后")],
                vec![PlainCell::plain("three"), PlainCell::plain("four")],
            ],
        };
        let plain = render(&t, &opts(40, false));
        let colored = render(&t, &opts(40, true));
        assert_eq!(colored.len(), plain.len());
        for (p, c) in plain.iter().zip(&colored) {
            assert_eq!(strip_ansi(c), *p);
        }
        assert!(colored[3].contains("\u{1b}[38;2;91;100;120m┃"));
        assert!(colored[4].contains("\u{1b}[38;2;91;100;120m┠"));
        assert!(
            colored[6].contains("\u{1b}[38;2;91;100;120m┠"),
            "reused separator keeps frame ink"
        );
        assert!(
            colored[7].contains("\u{1b}[38;2;91;100;120m│"),
            "reused inner divider keeps frame ink"
        );
    }

    #[test]
    fn header_only_table_still_closes() {
        let t = table(cols(), vec![]);
        let lines = render(&t, &opts(80, false));
        assert_eq!(lines.len(), 4);
        assert!(lines[3].starts_with('┗'));
    }

    #[test]
    fn no_columns_renders_nothing() {
        let t = table(vec![], vec![]);
        assert!(render(&t, &opts(80, false)).is_empty());
        assert!(render(&t, &flat_opts(80, false)).is_empty());
    }

    // ── 无边框（会话 shell 里的形状）─────────────────────────────

    /// 表头 + 数据行，两空格分列，没有一条框线；行尾不带空白。
    #[test]
    fn borderless_keeps_the_columns_and_drops_the_grid() {
        let t = table(cols(), vec![vec!["1", "22"], vec!["333", "4"]]);
        let lines = render(&t, &flat_opts(80, false));
        assert_eq!(lines, ["A    B", "1    22", "333  4"]);
    }

    /// 每行宽度不超过预算，且列对齐到同一偏移（显示列记账，CJK 不推歪）。
    #[test]
    fn borderless_lines_align_by_display_width() {
        let t = table(
            vec![
                PlainColumn::keep_natural("SESSION ID", ColumnKind::Compact),
                PlainColumn::new("NAME", ColumnKind::Narrative),
                PlainColumn::new("STATUS", ColumnKind::Compact),
            ],
            vec![
                vec!["20261009-210702-217d85f2", "调度者", "working"],
                vec!["x", "执行者一号：表格渲染", "idle"],
            ],
        );
        let lines = render(&t, &flat_opts(120, false));
        assert_eq!(lines.len(), 3, "{lines:?}");
        assert!(
            lines.iter().all(|line| !line.contains(['┃', '┏', '│'])),
            "无边框形状不该有框线：{lines:?}"
        );
        for line in &lines {
            assert!(
                UnicodeWidthStr::width(line.as_str()) <= 120,
                "超预算：{line:?}"
            );
            assert_eq!(*line, line.trim_end(), "行尾不该有补白：{line:?}");
        }
        // 第三列（STATUS）在每一行的起始列相同（按显示列，不按字节）。
        let column_start = |line: &str, value: &str| {
            let at = line.find(value).expect("cell present");
            UnicodeWidthStr::width(&line[..at])
        };
        assert_eq!(
            column_start(&lines[1], "working"),
            column_start(&lines[2], "idle"),
            "{lines:?}"
        );
        // id 是精确句柄：窄预算下也不截断。
        let narrow = render(&t, &flat_opts(40, false));
        assert!(narrow[1].contains("20261009-210702-217d85f2"), "{narrow:?}");
    }

    /// 着色只在要求时出现，去 ANSI 后与无色版逐字符相同（颜色不改几何）。
    #[test]
    fn borderless_colors_only_when_asked() {
        let t = table(cols(), vec![vec!["1", "2"]]);
        let plain = render(&t, &flat_opts(80, false));
        let colored = render(&t, &flat_opts(80, true));
        for (p, c) in plain.iter().zip(&colored) {
            assert_eq!(strip_ansi(c), *p);
        }
        assert!(
            colored[0].contains("\u{1b}[97;1m"),
            "表头仍是表头的墨：{:?}",
            colored[0]
        );
        assert!(
            !colored[1].contains("\u{1b}[38;2;91;100;120m"),
            "没有框线就没有框线的墨：{:?}",
            colored[1]
        );
    }

    /// 末列是空串时不留行尾空白（`wing branch` 的空 CONTENT 会走到这里）：
    /// 行尾空白是看不见的噪声，而「最后一列结束即行尾」是这个形状的承诺。
    #[test]
    fn borderless_never_leaves_trailing_blanks() {
        let t = table(cols(), vec![vec!["1", ""], vec!["2", "x"]]);
        let lines = render(&t, &flat_opts(80, false));
        for line in &lines {
            assert_eq!(*line, line.trim_end(), "行尾不该有补白：{line:?}");
        }
        assert_eq!(lines[1], "1", "末列为空就是行尾：{lines:?}");
        // 列宽仍按硬地板 / 最宽行算：`2` 与 `x` 之间的分隔不受上一行影响。
        assert_eq!(lines[2], "2    x", "{lines:?}");
    }

    /// 无边框的预算只花在两空格分列上：同样的终端宽度下，内容装得下就不截断。
    #[test]
    fn borderless_spends_the_budget_on_separators_only() {
        assert_eq!(borderless_overhead(1), 0);
        assert_eq!(borderless_overhead(2), 2);
        assert_eq!(borderless_overhead(6), 10);
        let t = table(
            vec![
                PlainColumn::new("A", ColumnKind::Compact),
                PlainColumn::new("B", ColumnKind::Compact),
            ],
            vec![vec!["aaaa", "bbbb"]],
        );
        // 内容 4 + 4 + 分隔 2 = 10：刚好放得下。
        let lines = render(&t, &flat_opts(10, false));
        assert_eq!(lines, ["A     B", "aaaa  bbbb"]);
    }
}
