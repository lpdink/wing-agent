//! Code block handling — state management, syntax highlighting, and rendering.
//!
//! Adapted from VTCode (MIT license). Simplified diff rendering;
//! full syntect highlighting is in `super::syntax`.

use ratatui::style::Style;

use super::RenderOpts;
use super::images::ImageOpts;
use super::parsing::{flush_current_line, prefix_prose_lines, push_blank_line};
use super::types::{MarkdownLine, MarkdownTheme, SegmentKind};
use crate::render::diff_highlight::DiffHighlighters;
use crate::render::diff_highlight::DiffSide;
use crate::render::syntax::highlight_code_lines;

/// Tracks the state of an in-progress code block.
#[derive(Clone, Debug)]
pub(crate) struct CodeBlockState {
    pub(crate) language: Option<String>,
    pub(crate) buffer: String,
    /// Render the buffered text as PROSE instead of a code block — the
    /// Thinking profile's indented (4-space) blocks, where the indentation
    /// means nesting, not code (see [`super::Profile`]).
    pub(crate) prose: bool,
}

/// Environment for rendering code block content.
pub(crate) struct CodeBlockRenderEnv<'a> {
    pub(crate) lines: &'a mut Vec<MarkdownLine>,
    pub(crate) current_line: &'a mut MarkdownLine,
    pub(crate) blockquote_depth: usize,
    pub(crate) list_continuation_prefix: &'a str,
    pub(crate) pending_list_prefix: &'a mut Option<String>,
    pub(crate) base_style: Style,
    pub(crate) theme: &'a MarkdownTheme,
    /// Available render width — diff rows pad their tinted background to it.
    /// None = unknown (no padding).
    pub(crate) width: Option<u16>,
    /// Render options of the enclosing document — a prose block re-parses
    /// with the same profile, minus the trailing-blank trim (the block's own
    /// end blank is this block's separator).
    pub(crate) opts: RenderOpts<'a>,
    /// The orchestrator's markdown renderer, injected so this module can
    /// re-parse a prose block as a nested document without depending on the
    /// parser (see [`render_prose_block`]).
    pub(crate) render_markdown:
        fn(&str, Style, &MarkdownTheme, Option<u16>, RenderOpts<'_>) -> Vec<MarkdownLine>,
}

/// Handle an event while inside a code block.
///
/// Returns `true` if the event was consumed (caller should skip further processing).
pub(crate) fn handle_code_block_event(
    event: &pulldown_cmark::Event<'_>,
    code_block: &mut Option<CodeBlockState>,
    env: &mut CodeBlockRenderEnv<'_>,
) -> bool {
    if code_block.is_none() {
        return false;
    }

    match event {
        pulldown_cmark::Event::Text(text) => {
            if let Some(state) = code_block.as_mut() {
                state.buffer.push_str(text);
            }
            true
        }
        pulldown_cmark::Event::End(pulldown_cmark::TagEnd::CodeBlock) => {
            finalize_code_block(env, code_block, false);
            true
        }
        _ => false,
    }
}

/// Finalize an unclosed code block (e.g., at end of input).
pub(crate) fn finalize_unclosed_code_block(
    code_block: &mut Option<CodeBlockState>,
    env: &mut CodeBlockRenderEnv<'_>,
) {
    finalize_code_block(env, code_block, false);
}

fn finalize_code_block(
    env: &mut CodeBlockRenderEnv<'_>,
    code_block: &mut Option<CodeBlockState>,
    append_trailing_blank_line: bool,
) {
    flush_current_line(
        env.lines,
        env.current_line,
        env.blockquote_depth,
        env.list_continuation_prefix,
        env.pending_list_prefix,
        env.theme,
    );
    if let Some(state) = code_block.take() {
        // The prose branch re-parses the block per nesting level, so it runs
        // on a budget (`PROSE_DEPTH_LIMIT`): past it the block renders as a
        // code block again instead of recursing deeper.
        let rendered = if state.prose && env.opts.prose_depth > 0 {
            render_prose_block(&state.buffer, env)
        } else {
            render_code_block(&state, env)
        };
        env.lines.extend(rendered);
        if append_trailing_blank_line {
            push_blank_line(env.lines);
        }
    }
}

/// Render a prose block (the Thinking profile's indented blocks): its
/// (already de-indented) text is re-parsed as a nested markdown document, so
/// inline code, emphasis, lists and even fenced blocks inside it render the
/// way the surrounding reasoning prose does, then spliced into the current
/// block with its prefix applied.
fn render_prose_block(text: &str, env: &mut CodeBlockRenderEnv<'_>) -> Vec<MarkdownLine> {
    let nested = (env.render_markdown)(
        text,
        env.base_style,
        env.theme,
        env.width,
        RenderOpts {
            prose_depth: env.opts.prose_depth - 1,
            trim_trailing_blank: false,
            // Indented blocks are re-parsed and then spliced in with the enclosing block's prefix, which shifts
            // every column: an anchor computed here would be misaligned, so nested renders never produce one (the
            // image keeps the link path — see `images`).
            images: ImageOpts::off(),
            ..env.opts
        },
    );
    prefix_prose_lines(
        nested,
        env.blockquote_depth,
        env.list_continuation_prefix,
        env.pending_list_prefix,
        env.theme,
    )
}

/// Render a complete code block with border, optional syntax highlighting,
/// and optional line numbers.
fn render_code_block(state: &CodeBlockState, env: &CodeBlockRenderEnv<'_>) -> Vec<MarkdownLine> {
    let mut lines = Vec::new();
    let border_style = env.theme.border;
    let has_language = state
        .language
        .as_ref()
        .is_some_and(|lang| !lang.trim().is_empty());

    // Top border.
    let label = if let Some(ref lang) = state.language
        && has_language
    {
        format!("┌─ {lang} ─")
    } else {
        "┌────────".to_string()
    };
    // The frame carries the enclosing block's prefix too: a quoted code block
    // whose bar stops at the frame reads as a broken quote (the content lines
    // do carry it — see `build_prefix`).
    let mut top = build_prefix(env);
    top.push_segment(SegmentKind::Border, border_style, &label);
    lines.push(top);

    // Determine if this is a diff block.
    let is_diff = state
        .language
        .as_ref()
        .is_some_and(|lang| lang.eq_ignore_ascii_case("diff"));

    // Render code lines.
    let code = state.buffer.trim_end_matches('\n');
    let source_lines: Vec<&str> = code.lines().collect();
    let line_count = source_lines.len();
    let show_line_numbers = has_language && !is_diff;

    let number_width = if show_line_numbers {
        line_count.max(1).to_string().len().max(3)
    } else {
        0
    };

    // Try syntax highlighting if we have a language.
    let highlighted = if has_language && !is_diff {
        let lang = state.language.as_deref().unwrap_or("");
        let ext = lang.split_whitespace().next().unwrap_or(lang);
        highlight_code_lines(code, Some(ext), env.theme)
    } else {
        None
    };

    if let Some(highlighted_lines) = highlighted {
        for (i, hl_line) in highlighted_lines.into_iter().enumerate() {
            let mut line = build_prefix(env);
            if show_line_numbers {
                let num = format!("{:>width$}  ", i + 1, width = number_width);
                line.push_segment(SegmentKind::Gutter, env.theme.code_block_gutter, &num);
            }
            line.push_segment(SegmentKind::Border, border_style, "│ ");
            for seg in hl_line.segments {
                line.segments.push(seg);
            }
            lines.push(line);
        }
    } else if is_diff {
        // Diff coloring: file summaries + one pass per side so the code keeps
        // its syntax colors under a tinted add/delete row background.
        let diff_blocks = group_diff_by_file(&source_lines);

        for block in &diff_blocks {
            // Emit file summary line if we have a path.
            if let Some(ref path) = block.path {
                let mut line = build_prefix(env);
                line.push_segment(SegmentKind::Border, border_style, "│ ");
                let summary = format!("▸ Edit {path} (+{} -{})", block.additions, block.deletions);
                line.push_segment(SegmentKind::CodeBlock, env.theme.diff_hunk, &summary);
                lines.push(line);
            }

            // One old/new highlighter pair for this file: a hunk can sit
            // inside a construct that only exists in one revision, and
            // context lines belong to both (so they advance both).
            let mut highlighters = DiffHighlighters::for_file(
                block.path.as_deref().unwrap_or_default(),
                None,
                env.theme.syntax,
            );

            for &row in &block.lines {
                let mut line = build_prefix(env);
                let (side, content) = match row {
                    DiffRow::Hunk(header) => {
                        line.push_segment(SegmentKind::Border, border_style, "│ ");
                        line.push_segment(SegmentKind::CodeBlock, env.theme.diff_hunk, header);
                        lines.push(line);
                        continue;
                    }
                    DiffRow::Code(side, content) => (Some(side), content),
                    DiffRow::Plain(content) => (None, content),
                };

                let (tint, marker_style, marker) = match side {
                    Some(DiffSide::Insert) => (env.theme.diff_add_bg, env.theme.diff_add, "+ "),
                    Some(DiffSide::Delete) => (env.theme.diff_del_bg, env.theme.diff_del, "- "),
                    Some(DiffSide::Context) => (Style::default(), env.theme.code_block, "  "),
                    None => (Style::default(), env.theme.code_block, ""),
                };

                line.push_segment(SegmentKind::Border, border_style.patch(tint), "│ ");
                if !marker.is_empty() {
                    line.push_segment(SegmentKind::CodeBlock, marker_style.patch(tint), marker);
                }
                let styled = highlighters.line(side.unwrap_or(DiffSide::Context), content);
                match styled {
                    Some(spans) => {
                        for (style, text) in spans {
                            line.push_segment(SegmentKind::CodeBlock, style.patch(tint), &text);
                        }
                    }
                    None => {
                        line.push_segment(
                            SegmentKind::CodeBlock,
                            env.theme.code_block.patch(tint),
                            content,
                        );
                    }
                }

                // Rows tinted as a band: pad so the background spans the block.
                if matches!(side, Some(DiffSide::Insert | DiffSide::Delete))
                    && let Some(width) = env.width
                {
                    pad_to_width(&mut line, width as usize, tint);
                }
                lines.push(line);
            }
        }
    } else {
        // Plain code block.
        for (i, src_line) in source_lines.iter().enumerate() {
            let mut line = build_prefix(env);
            if show_line_numbers {
                let num = format!("{:>width$}  ", i + 1, width = number_width);
                line.push_segment(SegmentKind::Gutter, env.theme.code_block_gutter, &num);
            }
            line.push_segment(SegmentKind::Border, border_style, "│ ");
            line.push_segment(SegmentKind::CodeBlock, env.theme.code_block, src_line);
            lines.push(line);
        }
    }

    // Bottom border (same prefix as the top one).
    let mut bottom = build_prefix(env);
    bottom.push_segment(SegmentKind::Border, border_style, "└────────");
    lines.push(bottom);

    lines
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DiffRow<'a> {
    Hunk(&'a str),
    Code(DiffSide, &'a str),
    Plain(&'a str),
}

#[derive(Default)]
struct DiffFileBlock<'a> {
    path: Option<String>,
    lines: Vec<DiffRow<'a>>,
    additions: usize,
    deletions: usize,
}

impl<'a> DiffFileBlock<'a> {
    fn push(&mut self, row: DiffRow<'a>) {
        match row {
            DiffRow::Code(DiffSide::Insert, _) => self.additions += 1,
            DiffRow::Code(DiffSide::Delete, _) => self.deletions += 1,
            _ => {}
        }
        self.lines.push(row);
    }
}

struct DiffHunk<'a> {
    indent: &'a str,
    // Missing counts keep the marker column usable after a malformed range or overrun.
    remaining: Option<(usize, usize)>,
}

impl<'a> DiffHunk<'a> {
    fn from_header(line: &'a str, header: &str) -> Option<Self> {
        let mut fields = header.split_ascii_whitespace();
        if fields.next()? != "@@" {
            return None;
        }
        let old_range = fields.next()?.strip_prefix('-')?;
        if !old_range.starts_with(|ch: char| ch.is_ascii_digit()) {
            return None;
        }
        let new_range = fields.next().and_then(|range| range.strip_prefix('+'));
        let remaining = if fields.next() == Some("@@") {
            range_count(old_range).zip(new_range.and_then(range_count))
        } else {
            None
        };
        Some(Self {
            indent: line.strip_suffix(header)?,
            remaining,
        })
    }

    fn consume(&mut self, side: DiffSide) -> bool {
        self.remaining = self.remaining.and_then(|(old, new)| {
            let old = old.checked_sub(usize::from(side != DiffSide::Insert))?;
            let new = new.checked_sub(usize::from(side != DiffSide::Delete))?;
            Some((old, new))
        });
        self.remaining == Some((0, 0))
    }
}

fn range_count(range: &str) -> Option<usize> {
    let (start, count) = range.split_once(',').unwrap_or((range, "1"));
    if start.is_empty()
        || ![start, count]
            .iter()
            .all(|part| part.bytes().all(|b| b.is_ascii_digit()))
    {
        return None;
    }
    count.parse().ok()
}

fn group_diff_by_file<'a>(source_lines: &[&'a str]) -> Vec<DiffFileBlock<'a>> {
    let mut blocks = Vec::new();
    let mut current: Option<DiffFileBlock<'a>> = None;
    let mut hunk: Option<DiffHunk<'a>> = None;

    for &src_line in source_lines {
        let trimmed = src_line.trim_start();
        let hunk_line = hunk
            .as_ref()
            .and_then(|hunk| src_line.strip_prefix(hunk.indent));

        // A body marker wins over metadata-like text at any later column.
        let row = if let Some((side, content)) = hunk_line.and_then(split_marker) {
            if let Some(active) = hunk.as_mut()
                && active.consume(side)
            {
                hunk = None;
            }
            DiffRow::Code(side, content)
        } else if hunk.is_some()
            && trimmed
                .strip_prefix('\\')
                .is_some_and(|note| note.trim_start() == "No newline at end of file")
        {
            continue;
        } else if let Some(path) = trimmed.strip_prefix("diff --git ") {
            blocks.extend(current.take());
            let file_path = path
                .rsplit_once(' ')
                .map_or(path, |(_, b)| b.strip_prefix("b/").unwrap_or(b));
            current = Some(DiffFileBlock {
                path: Some(file_path.to_owned()),
                ..DiffFileBlock::default()
            });
            hunk = None;
            continue;
        } else if trimmed.starts_with("@@") {
            hunk = DiffHunk::from_header(src_line, trimmed)
                .filter(|next| next.remaining != Some((0, 0)));
            DiffRow::Hunk(trimmed)
        } else if hunk.is_some() {
            DiffRow::Plain(src_line)
        } else if is_diff_metadata(trimmed) {
            continue;
        } else {
            loose_diff_row(src_line)
        };
        current.get_or_insert_with(DiffFileBlock::default).push(row);
    }

    blocks.extend(current);
    if blocks.is_empty() && !source_lines.is_empty() {
        let mut block = DiffFileBlock::default();
        for &src_line in source_lines {
            block.push(loose_diff_row(src_line));
        }
        blocks.push(block);
    }
    blocks
}

fn is_diff_metadata(line: &str) -> bool {
    line.starts_with('\\')
        || [
            "index ",
            "---",
            "+++",
            "new file",
            "deleted file",
            "rename ",
            "similarity ",
            "Binary files",
        ]
        .iter()
        .any(|prefix| line.starts_with(prefix))
}

fn split_marker(line: &str) -> Option<(DiffSide, &str)> {
    let side = match line.as_bytes().first()? {
        b'+' => DiffSide::Insert,
        b'-' => DiffSide::Delete,
        b' ' => DiffSide::Context,
        _ => return None,
    };
    Some((side, &line[1..]))
}

fn loose_diff_row(line: &str) -> DiffRow<'_> {
    let trimmed = line.trim_start();
    let marker_line = if trimmed.starts_with(['+', '-']) {
        trimmed
    } else {
        line
    };
    split_marker(marker_line).map_or(DiffRow::Plain(line), |(side, content)| {
        DiffRow::Code(side, content)
    })
}

/// Pad a diff row with background-tinted spaces so the band spans the block.
fn pad_to_width(line: &mut MarkdownLine, width: usize, tint: Style) {
    let used = line.width();
    if used < width {
        line.push_segment(SegmentKind::CodeBlock, tint, &" ".repeat(width - used));
    }
}

/// Build the prefix segments for a code block line (blockquote + list prefix).
///
/// Same two styles as the prose path (`parsing::block_prefix_segments`): a
/// quote's code lines must carry the same bar ink as its text lines, or one
/// vertical line comes out in two colours.
fn build_prefix(env: &CodeBlockRenderEnv<'_>) -> MarkdownLine {
    let mut line = MarkdownLine::default();
    for _ in 0..env.blockquote_depth {
        line.push_segment(SegmentKind::Border, env.theme.quote_bar, "│ ");
    }
    if !env.list_continuation_prefix.is_empty() {
        line.push_segment(
            SegmentKind::Marker,
            env.theme.marker,
            env.list_continuation_prefix,
        );
    }
    line
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn group_diff_single_file() {
        let lines = vec![
            "diff --git a/main.rs b/main.rs",
            "@@ -1,3 +1,3 @@",
            "-old",
            "+new",
            " context",
        ];
        let blocks = group_diff_by_file(&lines);
        assert_eq!(blocks.len(), 1);
        assert_eq!(blocks[0].path.as_deref(), Some("main.rs"));
        assert_eq!(blocks[0].additions, 1);
        assert_eq!(blocks[0].deletions, 1);
        assert_eq!(blocks[0].lines.len(), 4); // hunk header + -old + +new + context
    }

    #[test]
    fn group_diff_multiple_files() {
        let lines = vec![
            "diff --git a/a.rs b/a.rs",
            "+add_a",
            "diff --git a/b.rs b/b.rs",
            "-del_b",
        ];
        let blocks = group_diff_by_file(&lines);
        assert_eq!(blocks.len(), 2);
        assert_eq!(blocks[0].path.as_deref(), Some("a.rs"));
        assert_eq!(blocks[0].additions, 1);
        assert_eq!(blocks[0].deletions, 0);
        assert_eq!(blocks[1].path.as_deref(), Some("b.rs"));
        assert_eq!(blocks[1].additions, 0);
        assert_eq!(blocks[1].deletions, 1);
    }

    #[test]
    fn group_diff_no_file_boundary() {
        let lines = vec!["+added", "-removed", " context"];
        let blocks = group_diff_by_file(&lines);
        assert_eq!(blocks.len(), 1);
        assert!(blocks[0].path.is_none());
        assert_eq!(blocks[0].additions, 1);
        assert_eq!(blocks[0].deletions, 1);
    }

    #[test]
    fn group_diff_skips_metadata() {
        let lines = vec![
            "diff --git a/f.rs b/f.rs",
            "index abc123..def456",
            "--- a/f.rs",
            "+++ b/f.rs",
            "@@ -1 +1 @@",
            "-old",
            "+new",
        ];
        let blocks = group_diff_by_file(&lines);
        assert_eq!(blocks.len(), 1);
        // Only hunk header + change lines, metadata stripped.
        assert_eq!(blocks[0].lines.len(), 3);
    }

    #[test]
    fn loose_diff_row_markers() {
        use DiffRow::{Code, Plain};
        use DiffSide::{Context, Delete, Insert};

        for (source, expected) in [
            ("+added", Code(Insert, "added")),
            ("-gone", Code(Delete, "gone")),
            (" ctx", Code(Context, "ctx")),
            (" @pytest.fixture", Code(Context, "@pytest.fixture")),
            ("@pytest.fixture", Plain("@pytest.fixture")),
            ("    +  added", Code(Insert, "  added")),
            ("    -gone", Code(Delete, "gone")),
            ("     let x = 1;", Code(Context, "    let x = 1;")),
            (
                "\\ No newline at end of file",
                Plain("\\ No newline at end of file"),
            ),
        ] {
            assert_eq!(loose_diff_row(source), expected, "{source:?}");
        }
    }

    #[test]
    fn hand_written_hunk_labels_keep_loose_diff_markers() {
        use DiffRow::{Code, Hunk};
        use DiffSide::{Delete, Insert};

        for label in ["@@ updates @@", "@@ --- updates --- @@", "@@ - updates @@"] {
            let blocks = group_diff_by_file(&[label, "    -old", "    +new"]);
            assert_eq!(
                blocks[0].lines,
                [Hunk(label), Code(Delete, "old"), Code(Insert, "new"),]
            );
            assert_eq!((blocks[0].additions, blocks[0].deletions), (1, 1));
        }
    }

    #[test]
    fn hand_written_hunk_labels_end_the_previous_hunk() {
        use DiffRow::{Code, Hunk};
        use DiffSide::{Delete, Insert};

        for header in ["@@ -1,5 +1,5 @@", "@@ -1,no +1 @@"] {
            let blocks = group_diff_by_file(&[
                header,
                "-one",
                "+two",
                "@@ updates @@",
                "    -old",
                "    +new",
            ]);
            assert_eq!(
                blocks[0].lines,
                [
                    Hunk(header),
                    Code(Delete, "one"),
                    Code(Insert, "two"),
                    Hunk("@@ updates @@"),
                    Code(Delete, "old"),
                    Code(Insert, "new"),
                ]
            );
            assert_eq!((blocks[0].additions, blocks[0].deletions), (2, 2));
        }
    }

    #[test]
    fn markers_use_the_hunk_indent_and_preserve_content() {
        use DiffRow::{Code, Hunk};
        use DiffSide::{Context, Delete, Insert};

        let blocks = group_diff_by_file(&[
            "  --- a/example",
            "  +++ b/example",
            "  @@ -4,4 +4,4 @@ section",
            "   @@ -1 +1 @@",
            "   \\ No newline at end of file",
            "   - keep  ",
            "  --- a/deleted",
            "  \\ No newline at end of file",
            "  +++ b/added",
            "  \\ No newline at end of file",
        ]);
        assert_eq!(blocks.len(), 1);
        assert_eq!(blocks[0].path, None);
        assert_eq!((blocks[0].additions, blocks[0].deletions), (1, 1));
        assert_eq!(
            blocks[0].lines,
            [
                Hunk("@@ -4,4 +4,4 @@ section"),
                Code(Context, "@@ -1 +1 @@"),
                Code(Context, "\\ No newline at end of file"),
                Code(Context, "- keep  "),
                Code(Delete, "-- a/deleted"),
                Code(Insert, "++ b/added"),
            ]
        );
    }

    #[test]
    fn no_newline_notes_allow_misaligned_indentation() {
        use DiffRow::{Code, Hunk, Plain};
        use DiffSide::{Context, Delete, Insert};

        let blocks = group_diff_by_file(&[
            "  @@ -1,3 +1,3 @@",
            "  -old",
            "\\ No newline at end of file",
            "  +new",
            "  \\No newline at end of file",
            "   - keep",
            "  \\ actual unmarked text",
            "   end",
            "  --- a/next",
            "  +++ b/next",
        ]);
        assert_eq!(
            blocks[0].lines,
            [
                Hunk("@@ -1,3 +1,3 @@"),
                Code(Delete, "old"),
                Code(Insert, "new"),
                Code(Context, "- keep"),
                Plain("  \\ actual unmarked text"),
                Code(Context, "end"),
            ]
        );
        assert_eq!((blocks[0].additions, blocks[0].deletions), (1, 1));
    }

    #[test]
    fn zero_and_implicit_counts_allow_following_hunks_and_file_headers() {
        use DiffRow::{Code, Hunk};
        use DiffSide::{Delete, Insert};

        let blocks = group_diff_by_file(&[
            "diff --git a/a b/a",
            "@@ -0,0 +1 @@",
            "+++ added",
            "\\ No newline at end of file",
            "@@ -99999999999999999999999999999 +3,0 @@",
            "--- removed",
            "--- a/next",
            "+++ b/next",
            "diff --git a/b b/b",
            "@@ -1 +1 @@",
            "-before",
            "+after",
        ]);
        assert_eq!(blocks.len(), 2);
        assert_eq!(
            blocks[0].lines,
            [
                Hunk("@@ -0,0 +1 @@"),
                Code(Insert, "++ added"),
                Hunk("@@ -99999999999999999999999999999 +3,0 @@"),
                Code(Delete, "-- removed"),
            ]
        );
        assert_eq!(blocks[1].path.as_deref(), Some("b"));
        assert_eq!((blocks[1].additions, blocks[1].deletions), (1, 1));
    }

    #[test]
    fn invalid_counts_keep_rows_visible_and_resynchronize() {
        use DiffRow::{Code, Hunk, Plain};
        use DiffSide::{Delete, Insert};

        for header in [
            "@@ -1,no +1 @@",
            "@@ -1 +1",
            "@@ -1,99999999999999999999999999 +1 @@",
            "@@ -1,100 +1,100 @@",
            "@@ -1,0 +1,1 @@",
        ] {
            let blocks = group_diff_by_file(&[
                "diff --git a/a b/a",
                header,
                "--- lost",
                "stray text",
                "+++ gained",
                "@@ -4 +4 @@",
                "--- later",
                "+++ newer",
                "diff --git a/b b/b",
                "@@ -1,9 +1,9 @@",
                "diff --git a/c b/c",
                "@@ -1 +1 @@",
                "-last",
            ]);
            assert_eq!(blocks.len(), 3, "{header}");
            assert_eq!(
                blocks[0].lines,
                [
                    Hunk(header),
                    Code(Delete, "-- lost"),
                    Plain("stray text"),
                    Code(Insert, "++ gained"),
                    Hunk("@@ -4 +4 @@"),
                    Code(Delete, "-- later"),
                    Code(Insert, "++ newer"),
                ]
            );
            assert_eq!((blocks[0].additions, blocks[0].deletions), (2, 2));
            assert_eq!(blocks[2].path.as_deref(), Some("c"));
            assert_eq!(blocks[2].lines, [Hunk("@@ -1 +1 @@"), Code(Delete, "last")]);
        }
    }

    #[test]
    fn group_diff_empty() {
        let lines: Vec<&str> = vec![];
        let blocks = group_diff_by_file(&lines);
        assert!(blocks.is_empty());
    }
}
