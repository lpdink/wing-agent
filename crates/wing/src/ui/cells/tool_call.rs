//! ToolCallBlock — tool invocation with result display.
//!
//! Uses enum dispatch (`ToolRenderer`) for tool-specific header and result rendering. Known tools
//! get tailored display; unknown tools fall back to generic rendering.
//!
//! Header examples:
//!   ⦁ Bash(ls -la) 3s/30s        — execution elapsed/timeout
//!   ⦁ Read(wing/src/main.rs)
//!   ⦁ ReadImage(shot.png)   — basename only
//!   ⦁ Glob(src/**/*.ts, **/*.py)
//!
//! Result strategies:
//!   Hidden    — success result suppressed (Read, Write, Edit, Glob, Grep)
//!   Truncated — head/tail with ellipsis (Bash, ReadImage, fallback)
//!   Failed    — single-line preview with head/tail and visible line breaks
//!
//! `AskUserQuestion` has no renderer here on purpose: an ask is drawn by its own
//! event pair, and no cell of this kind is ever built for
//! it (the projection and the replay both skip it).

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use ratatui::style::Color;
use ratatui::style::Modifier;
use ratatui::style::Style;
use ratatui::text::Line;
use ratatui::text::Span;

use crate::config::SyntaxTheme;
use crate::config::ThemePalette;
use crate::protocol::ToolExecutionTiming;
use crate::render::markdown::types::MarkdownLine;
use crate::render::markdown::types::SegmentKind;
use crate::render::syntax;
use crate::shared::constants;
use crate::ui::cells::todo_msg::TodoMessage;
use crate::ui::cells::todo_msg::render_todo_items;

const FAILED_RESULT_KEEP_CHARS: usize = 47;
const FAILED_RESULT_ELLIPSIS: &str = "...";
const FAILED_RESULT_LINE_BREAK: &str = "↵";
const FAILED_RESULT_MAX_CHARS: usize = 2 * FAILED_RESULT_KEEP_CHARS + FAILED_RESULT_ELLIPSIS.len();
/// Number of trailing path segments to keep.
const PATH_SEGMENT_COUNT: usize = 6;
/// Maximum lines for Edit streaming new_string preview.
const EDIT_STREAM_MAX_NEW_LINES: usize = 20;
/// Maximum lines for Edit streaming old_string before collapsing.
const EDIT_STREAM_MAX_OLD_LINES: usize = 8;
/// Lines to keep at head/tail when collapsing old_string.
const EDIT_STREAM_OLD_COLLAPSE_KEEP: usize = 3;

// ── ToolStatus ──────────────────────────────────────────────────

/// Tool call status.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolStatus {
    /// Args still streaming from LLM (◌ hollow bullet, dim).
    Streaming,
    /// Args complete, tool executing or about to execute (⦁ solid, warning).
    Pending,
    Success,
    Failed,
}

impl ToolStatus {
    fn color(&self, palette: &ThemePalette) -> Color {
        match self {
            Self::Streaming => palette.dim,
            Self::Pending => palette.warning,
            Self::Success => palette.success,
            Self::Failed => palette.danger,
        }
    }

    fn bullet(&self) -> &'static str {
        match self {
            Self::Streaming => "◌",
            _ => "⦁",
        }
    }
}

// ── WriteHighlightCache ────────────────────────────────────────

/// Incremental syntax highlight cache for Write tool streaming.
///
/// Follows PI's `updateWriteHighlightCacheIncremental` strategy:
/// - Maintains raw_content + highlighted_lines cache
/// - On delta: only highlights new/changed lines (last line + appended lines)
/// - Uses single-line highlighting (no multi-line context) during streaming
#[derive(Debug, Clone)]
pub struct WriteHighlightCache {
    /// Raw content string seen so far.
    raw_content: String,
    /// Detected language name (syntect syntax name).
    lang: String,
    /// Which syntect theme the cached lines were highlighted with.
    syntax: SyntaxTheme,
    /// Highlighted output lines (one per source line).
    highlighted_lines: Vec<MarkdownLine>,
    /// Raw text of the last line (for O(1) incremental append).
    last_line_raw: String,
}

/// Maximum lines to display for streaming Write content.
const WRITE_STREAM_MAX_LINES: usize = 20;

/// Strip trailing `\r` for CRLF consistency.
fn strip_cr(s: &str) -> &str {
    s.strip_suffix('\r').unwrap_or(s)
}

impl WriteHighlightCache {
    /// Create or update the cache incrementally.
    ///
    /// Falls back to plain-text rendering when path has no detectable
    /// extension (LLMs may emit `content` before `path` in args JSON).
    /// When the real path arrives later, the lang mismatch triggers a
    /// full rebuild with proper syntax highlighting.
    pub fn update(
        cache: Option<WriteHighlightCache>,
        path: &str,
        content: &str,
        syntax_theme: SyntaxTheme,
    ) -> Option<WriteHighlightCache> {
        // Empty string → highlight_single_line returns None → plain_line fallback.
        let lang = syntax::detect_syntax_from_path(path).unwrap_or_default();

        let mut cache = match cache {
            Some(c)
                if c.lang == lang
                    && c.syntax == syntax_theme
                    && content.starts_with(&c.raw_content) =>
            {
                c
            }
            // Full rebuild: new cache or content doesn't match prefix.
            // Use split('\n') (not .lines()) to preserve trailing empty line
            // from content ending with '\n' — keeps incremental path consistent.
            _ => {
                let raw_lines: Vec<&str> = content.split('\n').collect();
                let highlighted: Vec<MarkdownLine> = raw_lines
                    .iter()
                    .map(|line| {
                        let clean = strip_cr(line);
                        syntax::highlight_single_line(clean, &lang, syntax_theme)
                            .unwrap_or_else(|| plain_line(clean))
                    })
                    .collect();
                let last_line_raw = raw_lines
                    .last()
                    .map(|s| strip_cr(s).to_string())
                    .unwrap_or_default();
                return Some(WriteHighlightCache {
                    raw_content: content.to_string(),
                    lang,
                    syntax: syntax_theme,
                    highlighted_lines: highlighted,
                    last_line_raw,
                });
            }
        };

        // Incremental: content is a prefix extension of cached content
        if content.len() == cache.raw_content.len() {
            return Some(cache); // No change
        }

        let delta = &content[cache.raw_content.len()..];
        cache.raw_content = content.to_string();

        // Split delta into segments by newline
        let segments: Vec<&str> = delta.split('\n').collect();

        if cache.highlighted_lines.is_empty() {
            cache.highlighted_lines.push(plain_line(""));
            cache.last_line_raw.clear();
        }

        // First segment extends the last cached line (O(1) via cached last_line_raw)
        let last_idx = cache.highlighted_lines.len() - 1;
        cache.last_line_raw.push_str(strip_cr(segments[0]));
        cache.highlighted_lines[last_idx] =
            syntax::highlight_single_line(&cache.last_line_raw, &cache.lang, syntax_theme)
                .unwrap_or_else(|| plain_line(&cache.last_line_raw));

        // Remaining segments are new lines
        for (i, segment) in segments[1..].iter().enumerate() {
            let clean = strip_cr(segment);
            cache.highlighted_lines.push(
                syntax::highlight_single_line(clean, &cache.lang, syntax_theme)
                    .unwrap_or_else(|| plain_line(clean)),
            );
            // Track last_line_raw for the final segment
            if i == segments.len() - 2 {
                cache.last_line_raw = clean.to_string();
            }
        }

        Some(cache)
    }
}

/// Create a plain (unstyled) MarkdownLine.
///
/// Kind is [`SegmentKind::CodeBlock`] to stay consistent with the
/// syntax-highlighted lines this fallback renders alongside.
fn plain_line(text: &str) -> MarkdownLine {
    let mut line = MarkdownLine::default();
    line.push_segment(SegmentKind::CodeBlock, Style::default(), text);
    line
}

// ── ResultStrategy ──────────────────────────────────────────────

/// How to render a successful tool result.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResultStrategy {
    /// Don't render result at all.
    Hidden,
    /// Render result in full (no truncation).
    Full,
    /// Head/tail with ellipsis (current default).
    Truncated,
}

// ── ToolRenderer ────────────────────────────────────────────────

/// Tool-specific rendering dispatch. Each variant defines how the tool's
/// header args and result strategy are rendered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ToolRenderer {
    Bash,
    Read,
    /// ReadImage — like Read's family, but the image envelope is shown as a
    /// regular (single-line) result and the header shows the basename only.
    ReadImage,
    Write,
    Edit,
    Glob,
    Grep,
    /// Mostly unreachable in `result_strategy` — TodoWrite results are
    /// intercepted by `App::handle_tool_result` and rendered as `TodoMessage`
    /// cells. Only the pending state briefly uses this variant.
    TodoWrite,
    Fallback,
}

impl ToolRenderer {
    fn from_name(name: &str) -> Self {
        match name {
            constants::TOOL_BASH => Self::Bash,
            constants::TOOL_READ => Self::Read,
            constants::TOOL_READ_IMAGE => Self::ReadImage,
            constants::TOOL_WRITE => Self::Write,
            constants::TOOL_EDIT => Self::Edit,
            constants::TOOL_GLOB => Self::Glob,
            constants::TOOL_GREP => Self::Grep,
            constants::TOOL_TODO => Self::TodoWrite,
            _ => Self::Fallback,
        }
    }

    /// Build the args portion of the header, e.g. `"(path)"` or `"(path, pattern)"`.
    ///
    /// Returns empty string when there's nothing meaningful to display.
    /// The returned string does NOT include a leading space — the caller
    /// controls spacing.
    fn header_args(&self, args: &serde_json::Value) -> String {
        match self {
            Self::Bash => {
                let cmd = args
                    .get("command")
                    .and_then(|v| v.as_str())
                    .map(command_one_line)
                    .unwrap_or_default();
                if cmd.is_empty() {
                    String::new()
                } else {
                    format!("({cmd})")
                }
            }
            Self::Read | Self::Write | Self::Edit => {
                let path = args
                    .get("path")
                    .and_then(|v| v.as_str())
                    .map(|p| truncate_path_segments(p, PATH_SEGMENT_COUNT))
                    .unwrap_or_default();
                if path.is_empty() {
                    String::new()
                } else {
                    format!("({path})")
                }
            }
            // ReadImage: basename only — the envelope carries the absolute
            // path, and the card header is one short line.
            Self::ReadImage => {
                let name = args
                    .get("path")
                    .and_then(|v| v.as_str())
                    .map(read_image_basename)
                    .unwrap_or_default();
                if name.is_empty() {
                    String::new()
                } else {
                    format!("({name})")
                }
            }
            Self::Glob | Self::Grep => {
                let path = args
                    .get("path")
                    .and_then(|v| v.as_str())
                    .map(|p| truncate_path_segments(p, PATH_SEGMENT_COUNT))
                    .unwrap_or_default();
                let pattern = args.get("pattern").and_then(|v| v.as_str()).unwrap_or("");
                match (path.is_empty(), pattern.is_empty()) {
                    (true, true) => String::new(),
                    (true, false) => format!("({pattern})"),
                    (false, true) => format!("({path})"),
                    (false, false) => format!("({path}, {pattern})"),
                }
            }
            Self::TodoWrite => {
                let Some(todos) = args.get("todos").and_then(|v| v.as_array()) else {
                    return String::new();
                };
                let total = todos.len();
                if total == 0 {
                    return String::new();
                }
                let open = todos
                    .iter()
                    .filter(|t| t.get("status").and_then(|s| s.as_str()) != Some("completed"))
                    .count();
                format!("({total} items · {open} open)")
            }
            Self::Fallback => fallback_args_summary(args),
        }
    }

    /// Result display strategy for successful tool calls.
    fn result_strategy(&self) -> ResultStrategy {
        match self {
            Self::Read | Self::Write | Self::Edit | Self::Glob | Self::Grep | Self::TodoWrite => {
                ResultStrategy::Hidden
            }
            // ReadImage: the envelope is a single text line the user should see (mime / dimensions / size / id).
            // Truncated keeps it visible whole for short results and still folds head/tail if a future envelope grows.
            Self::Bash | Self::ReadImage | Self::Fallback => ResultStrategy::Truncated,
        }
    }
}

// ── ToolCallBlock ───────────────────────────────────────────────

/// A tool invocation block showing name, args summary, and result.
#[derive(Debug, Clone)]
pub struct ToolCallBlock {
    pub tool_name: String,
    pub tool_args: serde_json::Value,
    pub tool_call_id: String,
    pub status: ToolStatus,
    pub result: Option<String>,
    /// Local monotonic anchor derived from the last running timing update.
    pub started_at: Option<Instant>,
    /// Server-measured duration for a completed call, in whole seconds.
    duration_secs: Option<u64>,
    timeout_secs: Option<f64>,
    /// Incremental syntax highlight cache for Write/Edit streaming.
    /// Write: file content preview. Edit: new_string preview.
    /// Mutually exclusive per tool — a block is never both Write and Edit.
    pub stream_highlight: Option<WriteHighlightCache>,
    /// Edit streaming: old_string lines (rendered red, no highlight).
    edit_old_lines: Vec<String>,
    /// TodoWrite streaming: partial todo list parsed from streaming args.
    todo_stream: Option<TodoMessage>,
    /// Raw args text accumulated from streaming fragments. Cleared when
    /// authoritative args arrive (`set_final_args`) to release memory.
    args_buffer: String,
    /// Whether `args_buffer` holds fragments not yet parsed into
    /// `tool_args` / the streaming caches. Fragments append in O(1); the
    /// parse runs once per frame via [`Self::flush_pending_args`] — a
    /// per-fragment parse would be O(accumulated payload) per event.
    args_dirty: bool,
    /// The whole-second value of the pending Bash timer that the render
    /// cache currently materializes. [`Self::tick_timer`] invalidates
    /// only when the *displayed* value moves: the heartbeat runs at
    /// 100 ms, but the display ([`Self::timer_text`]) is second-granular.
    timer_shown_secs: Option<u64>,
    /// Test seam: how many times the deferred args parse actually ran
    /// (the acceptance counter for the O(1)-append contract — it must
    /// track frames, not fragments).
    #[cfg(test)]
    pub(crate) args_parse_count: usize,
}

impl ToolCallBlock {
    pub fn new(tool_name: String, tool_args: serde_json::Value, tool_call_id: String) -> Self {
        Self {
            tool_name,
            tool_args,
            tool_call_id,
            status: ToolStatus::Pending,
            result: None,
            started_at: None,
            duration_secs: None,
            timeout_secs: None,
            stream_highlight: None,
            edit_old_lines: Vec::new(),
            todo_stream: None,
            args_buffer: String::new(),
            args_dirty: false,
            timer_shown_secs: None,
            #[cfg(test)]
            args_parse_count: 0,
        }
    }

    /// Create a streaming cell. Args arrive via `append_args_fragment`
    /// and are parsed locally — the backend sends raw text only.
    pub fn new_streaming(tool_name: String, tool_call_id: String) -> Self {
        Self {
            tool_name,
            tool_args: serde_json::Value::Object(serde_json::Map::new()),
            tool_call_id,
            status: ToolStatus::Streaming,
            result: None,
            started_at: None,
            duration_secs: None,
            timeout_secs: None,
            stream_highlight: None,
            edit_old_lines: Vec::new(),
            todo_stream: None,
            args_buffer: String::new(),
            args_dirty: false,
            timer_shown_secs: None,
            #[cfg(test)]
            args_parse_count: 0,
        }
    }

    pub fn set_result(&mut self, result: String, success: bool) {
        self.result = Some(result);
        self.status = if success {
            ToolStatus::Success
        } else {
            ToolStatus::Failed
        };
        self.discard_timer();
    }

    /// Drop a running timer when its completion time is unknown.
    pub fn discard_timer(&mut self) {
        self.started_at = None;
        self.timer_shown_secs = None;
    }

    /// Append a raw args fragment (ToolCallStreamEvent). O(1): the text is
    /// pushed and marked dirty — the parse, the highlight refresh and the
    /// render-cache invalidation are deferred to the frame boundary
    /// ([`Self::flush_pending_args`], called once per frame per cell).
    ///
    /// Parsing per fragment re-parses the whole accumulated buffer
    /// (O(payload) per event, O(n²) per stream) and invalidates the cell's
    /// render cache every event — the exact cost that filled the event
    /// channel during large Write/Bash streams.
    pub fn append_args_fragment(&mut self, fragment: &str) {
        self.args_buffer.push_str(fragment);
        self.args_dirty = true;
    }

    /// Frame-boundary flush: parse everything appended since the last
    /// flush and refresh the streaming caches. Returns whether a parse ran
    /// (i.e. the cell's rendered content may have changed) so the caller
    /// can invalidate its render cache exactly once per frame.
    pub fn flush_pending_args(&mut self, syntax: SyntaxTheme) -> bool {
        if !self.args_dirty {
            return false;
        }
        self.args_dirty = false;
        let parsed = crate::util::partial_json::parse_streaming_json(&self.args_buffer);
        // Tool args are always a JSON object; ignore malformed non-object partials.
        let args = match parsed {
            obj @ serde_json::Value::Object(_) => obj,
            _ => serde_json::Value::Object(serde_json::Map::new()),
        };
        self.apply_args(args, syntax);
        #[cfg(test)]
        {
            self.args_parse_count += 1;
        }
        true
    }

    pub fn set_execution_timing(&mut self, timing: ToolExecutionTiming) {
        let elapsed = Duration::from_millis(timing.elapsed_ms);
        self.timeout_secs = timing.timeout_secs;
        if timing.running {
            self.started_at = Instant::now().checked_sub(elapsed);
            self.timer_shown_secs = self.started_at.map(|at| at.elapsed().as_secs());
            self.duration_secs = None;
        } else {
            self.discard_timer();
            self.duration_secs = Some(elapsed.as_secs());
        }
    }

    /// Advance the pending Bash timer if its *displayed* value has moved
    /// since the cache last materialized it. Returns whether the cell must
    /// be invalidated.
    ///
    /// The heartbeat that drives this runs at 100 ms, but the display
    /// ([`Self::timer_text`]) is whole seconds, so a tick that lands inside
    /// the same second is a no-op — invalidating on every tick re-rendered
    /// the cell 10×/s for a value that changed 1×/s.
    pub fn tick_timer(&mut self) -> bool {
        let shown = self.started_at.map(|s| s.elapsed().as_secs());
        if shown == self.timer_shown_secs {
            return false;
        }
        // `started_at` cleared (no timer displayed) — nothing to redraw.
        if shown.is_none() {
            self.timer_shown_secs = None;
            return false;
        }
        self.timer_shown_secs = shown;
        true
    }

    /// Set authoritative parsed args (execution start), transition to
    /// Pending, and release all streaming state. Self-contained — callers
    /// do not need a separate status transition.
    pub fn set_final_args(&mut self, args: serde_json::Value) {
        self.status = ToolStatus::Pending;
        self.args_buffer = String::new();
        self.args_dirty = false;
        self.stream_highlight = None;
        self.edit_old_lines.clear();
        self.todo_stream = None;
        self.tool_args = args;
    }

    /// Shared args application: refresh streaming caches, store args.
    fn apply_args(&mut self, args: serde_json::Value, syntax: SyntaxTheme) {
        match self.tool_name.as_str() {
            constants::TOOL_WRITE => {
                let path = args.get("path").and_then(|v| v.as_str()).unwrap_or("");
                let content = args.get("content").and_then(|v| v.as_str()).unwrap_or("");
                if !content.is_empty() {
                    self.stream_highlight = WriteHighlightCache::update(
                        self.stream_highlight.take(),
                        path,
                        content,
                        syntax,
                    );
                }
            }
            constants::TOOL_EDIT => {
                let path = args.get("path").and_then(|v| v.as_str()).unwrap_or("");
                let old_string = args
                    .get("old_string")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                let new_string = args
                    .get("new_string")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");

                // old_string: full re-split each time (typically short).
                // Use split('\n') + strip_cr to match WriteHighlightCache semantics.
                if !old_string.is_empty() {
                    self.edit_old_lines = old_string
                        .split('\n')
                        .map(|l| strip_cr(l).to_string())
                        .collect();
                }

                // new_string: incremental highlight (shares stream_highlight cache;
                // Write and Edit are mutually exclusive per block).
                if !new_string.is_empty() {
                    self.stream_highlight = WriteHighlightCache::update(
                        self.stream_highlight.take(),
                        path,
                        new_string,
                        syntax,
                    );
                }
            }
            constants::TOOL_TODO => {
                self.todo_stream = TodoMessage::from_tool_args(&args);
            }
            _ => {}
        }
        self.tool_args = args;
    }

    /// Render to lines.
    pub fn to_lines(&self, palette: &ThemePalette, max_output: usize) -> Vec<Line<'static>> {
        let renderer = ToolRenderer::from_name(&self.tool_name);
        let status = self.status;
        // Three registers on the header line: the bullet carries the status colour, the name is the anchor (bold,
        // primary text), and args + timer stay quiet — a full screen of calls reads as names first, parameters second.
        let name_style = Style::default()
            .fg(palette.text)
            .add_modifier(Modifier::BOLD);
        let dim = Style::default().fg(palette.dim);

        // Header: ⦁ ToolName(args) [timer]
        // Args and the (Bash-only) timer share the quiet register.
        let args_part = renderer.header_args(&self.tool_args);

        let mut header_spans = vec![
            Span::styled(status.bullet(), Style::default().fg(status.color(palette))),
            Span::raw(" "),
            Span::styled(self.tool_name.clone(), name_style),
            Span::styled(args_part, dim),
        ];

        // Bash timer: appended as dim text after args.
        if renderer == ToolRenderer::Bash {
            let timer = self.timer_text();
            if !timer.is_empty() {
                header_spans.push(Span::raw(" "));
                header_spans.push(Span::styled(timer, dim));
            }
        }

        let header = Line::from(header_spans);
        let mut lines = vec![header];

        // Write streaming: render highlighted content preview.
        if status == ToolStatus::Streaming
            && renderer == ToolRenderer::Write
            && let Some(ref cache) = self.stream_highlight
        {
            let total = cache.highlighted_lines.len();
            let show_count = total.min(WRITE_STREAM_MAX_LINES);
            let start = total.saturating_sub(show_count);
            if start > 0 {
                let dim = Style::default().fg(palette.dim);
                lines.push(Line::from(Span::styled(
                    format!("    … +{start} lines"),
                    dim,
                )));
            }
            for hl_line in &cache.highlighted_lines[start..] {
                let mut spans: Vec<Span<'static>> =
                    vec![Span::styled("    ", Style::default().fg(palette.dim))];
                for seg in &hl_line.segments {
                    spans.push(Span::styled(seg.text.clone(), seg.style));
                }
                lines.push(Line::from(spans));
            }
        }

        // Edit streaming: live diff preview, styled like the final DiffView — `-` rows on the delete tint, `+` rows on
        // the add tint, the new text syntax-highlighted. Bands are text-wide only: this layer has no width budget (the
        // preview is transient and replaced by the real diff cell once the tool result lands).
        if status == ToolStatus::Streaming && renderer == ToolRenderer::Edit {
            let dim_style = Style::default().fg(palette.dim);
            let del_tint = Style::default().bg(palette.diff_del_bg);
            let add_tint = Style::default().bg(palette.diff_add_bg);
            let del_marker = Style::default().fg(palette.danger).bold().patch(del_tint);
            let add_marker = Style::default().fg(palette.success).bold().patch(add_tint);
            let del_text = del_tint;
            let old_collapsed = |line: &str| {
                Line::from(vec![
                    Span::styled("    ", Style::default().patch(del_tint)),
                    Span::styled("- ", del_marker),
                    Span::styled(line.to_string(), del_text),
                ])
            };

            // old_string lines (delete tint, no syntax highlight).
            if !self.edit_old_lines.is_empty() {
                let total = self.edit_old_lines.len();
                if total > EDIT_STREAM_MAX_OLD_LINES {
                    // Collapse: keep head + tail, insert gap indicator.
                    let keep = EDIT_STREAM_OLD_COLLAPSE_KEEP;
                    debug_assert!(
                        keep * 2 < EDIT_STREAM_MAX_OLD_LINES,
                        "KEEP*2 must be < MAX_OLD to avoid overlap/underflow"
                    );
                    for line in &self.edit_old_lines[..keep] {
                        lines.push(old_collapsed(line));
                    }
                    let omitted = total - keep * 2;
                    lines.push(Line::from(Span::styled(
                        format!("    ⋮ {omitted} lines"),
                        dim_style,
                    )));
                    for line in &self.edit_old_lines[total - keep..] {
                        lines.push(old_collapsed(line));
                    }
                } else {
                    for line in &self.edit_old_lines {
                        lines.push(old_collapsed(line));
                    }
                }
            }

            // new_string lines (add tint, syntax highlighted).
            if let Some(ref cache) = self.stream_highlight {
                let total = cache.highlighted_lines.len();
                let show_count = total.min(EDIT_STREAM_MAX_NEW_LINES);
                let start = total.saturating_sub(show_count);
                if start > 0 {
                    lines.push(Line::from(Span::styled(
                        format!("    ⋮ {start} lines"),
                        dim_style,
                    )));
                }
                for hl_line in &cache.highlighted_lines[start..] {
                    let mut spans: Vec<Span<'static>> = vec![
                        Span::styled("    ", add_tint),
                        Span::styled("+ ", add_marker),
                    ];
                    for seg in &hl_line.segments {
                        spans.push(Span::styled(seg.text.clone(), seg.style.patch(add_tint)));
                    }
                    lines.push(Line::from(spans));
                }
            }
        }

        // TodoWrite streaming: render partial todo list.
        if status == ToolStatus::Streaming
            && renderer == ToolRenderer::TodoWrite
            && let Some(ref todo) = self.todo_stream
        {
            lines.extend(render_todo_items(&todo.items, palette));
        }

        // Result rendering.
        if let Some(ref result) = self.result {
            match status {
                ToolStatus::Failed => {
                    let preview = failed_result_preview(result);
                    lines.push(result_line(&preview, "  └ ", palette));
                }
                ToolStatus::Success => match renderer.result_strategy() {
                    ResultStrategy::Hidden => {
                        // No result lines.
                    }
                    ResultStrategy::Full => {
                        // Render all result lines.
                        for (i, raw) in result.lines().enumerate() {
                            let prefix = if i == 0 { "  └ " } else { "    " };
                            lines.push(result_line(raw, prefix, palette));
                        }
                    }
                    ResultStrategy::Truncated => {
                        render_truncated_result(&mut lines, result, max_output, palette);
                    }
                },
                ToolStatus::Pending | ToolStatus::Streaming => {
                    // Pending/streaming tools don't have results yet.
                }
            }
        }

        lines.push(Line::from(""));
        lines
    }
}

// ── Path / command helpers ──────────────────────────────────────

/// Truncate a path to the last `n` segments.
///
/// "/Users/abiter/Documents/ws/mine/OpenWing/libs/core/wing/tools/bash.py"
/// with n=6 → "OpenWing/libs/core/wing/tools/bash.py"
///
/// If the path has ≤ n segments, returns it unchanged.
fn truncate_path_segments(path: &str, n: usize) -> String {
    // Normalize: strip trailing slash.
    let path = path.trim_end_matches('/');
    let segments: Vec<&str> = path.split('/').collect();
    if segments.len() <= n {
        return path.to_string();
    }
    segments[segments.len() - n..].join("/")
}

/// Basename for the ReadImage card title.
///
/// The model occasionally emits padded strings or Windows-style paths, so
/// this is stricter than `truncate_path_segments(_, 1)`: whitespace is
/// trimmed, `\` normalized to `/`, then the last segment is taken
/// (`/abs/dir/` → `dir`, mirroring POSIX `basename`). Empty when no usable
/// segment is left — the caller then renders no parentheses.
fn read_image_basename(path: &str) -> String {
    let normalized = path.trim().replace('\\', "/");
    normalized
        .trim_end_matches('/')
        .rsplit('/')
        .next()
        .unwrap_or_default()
        .to_string()
}

/// Collapse a multi-line command into a single line without truncation.
///
/// Replaces `\r\n` and `\n` with `⏎`. The full command is preserved —
/// terminal wrapping handles long lines.
fn command_one_line(cmd: &str) -> String {
    cmd.trim().replace("\r\n", "⏎").replace('\n', "⏎")
}

impl ToolCallBlock {
    /// Display elapsed time while running and server-measured duration on completion.
    fn timer_text(&self) -> String {
        let elapsed = self
            .duration_secs
            .or_else(|| self.started_at.map(|started| started.elapsed().as_secs()));
        let Some(elapsed) = elapsed else {
            return String::new();
        };
        match self.timeout_secs {
            Some(timeout) => format!("{elapsed}s/{timeout}s"),
            None => format!("{elapsed}s"),
        }
    }
}

/// Fallback args summary for unknown tools (key=value pairs, truncated).
///
/// Renders every arg as-is: no per-name denylist. A `description` arg may be a
/// remote tool's own meaningful field, not the auto-added slot (that one only
/// ever rides on `Bash`, which has its own renderer and never lands here).
///
/// Returns the summary WITHOUT a leading space — caller controls spacing.
fn fallback_args_summary(args: &serde_json::Value) -> String {
    match args {
        serde_json::Value::Object(map) => {
            let parts: Vec<String> = map
                .iter()
                .map(|(k, v)| {
                    let val = match v {
                        serde_json::Value::String(s) => truncate_by_chars(s, 50),
                        other => {
                            let s = other.to_string();
                            truncate_by_chars(&s, 50)
                        }
                    };
                    format!("{k}={val}")
                })
                .collect();
            if parts.is_empty() {
                String::new()
            } else {
                parts.join(" ")
            }
        }
        _ => String::new(),
    }
}

/// Render truncated result (head/tail with ellipsis).
fn render_truncated_result(
    lines: &mut Vec<Line<'static>>,
    result: &str,
    max_output: usize,
    palette: &ThemePalette,
) {
    let result_lines: Vec<&str> = result.lines().collect();
    let total = result_lines.len();

    if total <= max_output * 2 {
        for (i, raw) in result_lines.iter().enumerate() {
            let prefix = if i == 0 { "  └ " } else { "    " };
            lines.push(result_line(raw, prefix, palette));
        }
    } else {
        for (i, raw) in result_lines[..max_output].iter().enumerate() {
            let prefix = if i == 0 { "  └ " } else { "    " };
            lines.push(result_line(raw, prefix, palette));
        }
        let omitted = total - max_output * 2;
        let dim = Style::default().fg(palette.dim);
        lines.push(Line::from(Span::styled(
            format!("    … +{omitted} lines"),
            dim,
        )));
        for raw in &result_lines[total - max_output..] {
            lines.push(result_line(raw, "    ", palette));
        }
    }
}

/// Build a result line with prefix and tool_result style.
fn result_line(text: &str, prefix: &str, palette: &ThemePalette) -> Line<'static> {
    Line::from(vec![
        Span::styled(prefix.to_string(), Style::default().fg(palette.dim)),
        Span::styled(text.to_string(), Style::default().fg(palette.tool_result)),
    ])
}

/// Flatten line breaks and retain complete graphemes within the scalar budgets.
/// Unicode previews are rescanned when rebuilt, including when the chat width changes.
fn failed_result_preview(result: &str) -> String {
    if result.is_ascii() {
        return ascii_failed_result_preview(result);
    }

    let mut preview = String::new();
    let mut head_end = 0;
    let mut head_before_grapheme = 0;
    let mut previous_scalar = None;
    let mut previous_was_marker = false;
    let mut tail = VecDeque::with_capacity(FAILED_RESULT_KEEP_CHARS);
    let mut total_chars = 0;

    // Ratatui filters out control characters when segmenting a span. Handle them separately
    // so CRLF becomes one marker and other controls retain their existing treatment.
    let mut chunks = result.split_inclusive(char::is_control).peekable();
    while let Some(chunk) = chunks.next() {
        let text = chunk.strip_suffix(char::is_control).unwrap_or(chunk);
        let separator = match &chunk[text.len()..] {
            "\r" if chunks.peek() == Some(&"\n") => "",
            "\r" | "\n" => FAILED_RESULT_LINE_BREAK,
            control => control,
        };
        let span = Span::raw(text);
        let graphemes = span
            .styled_graphemes(Style::default())
            .map(|grapheme| grapheme.symbol)
            .chain(Some(separator).filter(|separator| !separator.is_empty()));
        for grapheme in graphemes {
            let is_marker = grapheme == FAILED_RESULT_LINE_BREAK;
            let continues = (previous_was_marker || is_marker)
                && previous_scalar
                    .zip(grapheme.chars().next())
                    .is_some_and(|(left, right)| joined_across_line_break_marker(left, right));
            previous_scalar = grapheme.chars().next_back();
            previous_was_marker = is_marker;
            if !continues {
                head_before_grapheme = head_end;
            }

            let chars = grapheme.chars().count();
            total_chars += chars;
            if total_chars <= FAILED_RESULT_MAX_CHARS {
                preview.push_str(grapheme);
            }
            if total_chars <= FAILED_RESULT_KEEP_CHARS {
                head_end = preview.len();
            } else if continues {
                head_end = head_before_grapheme;
            }

            if chars > FAILED_RESULT_KEEP_CHARS {
                tail.clear();
            } else {
                let excess = (tail.len() + chars).saturating_sub(FAILED_RESULT_KEEP_CHARS);
                tail.drain(..excess);
                tail.extend(
                    grapheme
                        .chars()
                        .enumerate()
                        .map(|(index, ch)| (ch, continues || index > 0)),
                );
            }
        }
    }

    if total_chars > FAILED_RESULT_MAX_CHARS {
        preview.truncate(head_end);
        preview.push_str(FAILED_RESULT_ELLIPSIS);
        for (ch, _) in tail.into_iter().skip_while(|&(_, continues)| continues) {
            preview.push(ch);
        }
    }
    preview
}

fn ascii_failed_result_preview(result: &str) -> String {
    // The normalized ASCII input has no multi-scalar clusters, so only its ends need decoding.
    let chars = result
        .bytes()
        .enumerate()
        .filter_map(|(index, byte)| match byte {
            b'\r' if result.as_bytes().get(index + 1) == Some(&b'\n') => None,
            b'\r' | b'\n' => Some('↵'),
            byte => Some(char::from(byte)),
        });
    let mut head = chars.clone();
    let mut preview: String = head.by_ref().take(FAILED_RESULT_MAX_CHARS).collect();
    if head.next().is_some() {
        let (end, _) = preview
            .char_indices()
            .nth(FAILED_RESULT_KEEP_CHARS)
            .expect("full preview");
        preview.truncate(end);
        preview.push_str(FAILED_RESULT_ELLIPSIS);
        let mut tail = ['\0'; FAILED_RESULT_KEEP_CHARS];
        for (slot, ch) in tail.iter_mut().rev().zip(chars.rev()) {
            *slot = ch;
        }
        preview.extend(tail);
    }
    preview
}

fn joined_across_line_break_marker(left: char, right: char) -> bool {
    // The marker has Unicode grapheme class Other, so its boundary only depends on its neighbor.
    let mut pair = [0; 8];
    let mid = left.encode_utf8(&mut pair).len();
    let end = mid + right.encode_utf8(&mut pair[mid..]).len();
    let pair = std::str::from_utf8(&pair[..end]).expect("two encoded Unicode scalars");
    Span::raw(pair)
        .styled_graphemes(Style::default())
        .next()
        .is_some_and(|whole| whole.symbol == pair)
}

/// Truncate a string by character count (not bytes), adding "..." if truncated.
///
/// Safe for UTF-8: operates on chars, not bytes.
pub fn truncate_by_chars(s: &str, max_chars: usize) -> String {
    let char_count = s.chars().count();
    if char_count <= max_chars {
        s.to_string()
    } else {
        let truncated: String = s.chars().take(max_chars.saturating_sub(3)).collect();
        format!("{truncated}...")
    }
}

#[cfg(test)]
mod tests {

    use super::*;
    use crate::config::ThemePalette;
    use serde_json::json;

    fn p() -> ThemePalette {
        ThemePalette::default()
    }

    fn lines_text(lines: &[Line<'_>]) -> String {
        lines
            .iter()
            .map(|l| l.to_string())
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// Mirror the production frame flow for a streaming cell: the fragment
    /// appends in O(1), then the frame-boundary flush parses it. Tests that
    /// are about *rendering* use this; tests about the deferral itself call
    /// the two steps separately.
    fn stream_args(block: &mut ToolCallBlock, fragment: &str) {
        block.append_args_fragment(fragment);
        block.flush_pending_args(crate::config::SyntaxTheme::Dark);
    }

    /// The header's three registers, pinned: status-colored bullet, the tool
    /// name in bold primary text, and the args in the quiet register. This is
    /// the hierarchy the eye scans a column of calls by — a silent drift back
    /// to one all-bold run would not fail any text assertion.
    #[test]
    fn test_header_spans_carry_the_three_registers() {
        let mut ok = ToolCallBlock::new(
            "Bash".into(),
            json!({ "command": "ls -la" }),
            "call-1".into(),
        );
        ok.set_result("ok".into(), true);
        let lines = ok.to_lines(&p(), 10);
        let header = &lines[0];
        let find = |needle: &str| {
            header
                .spans
                .iter()
                .find(|s| s.content.contains(needle))
                .unwrap_or_else(|| panic!("no span containing {needle:?}: {header:?}"))
        };

        let bullet = find("⦁");
        assert_eq!(bullet.style.fg, Some(p().success), "bullet = status color");
        let name = find("Bash");
        assert_eq!(name.style.fg, Some(p().text), "name = primary text");
        assert!(
            name.style.add_modifier.contains(Modifier::BOLD),
            "name must stay bold: {name:?}"
        );
        let args = find("ls -la");
        assert_eq!(args.style.fg, Some(p().dim), "args = quiet register");
        assert!(
            !args.style.add_modifier.contains(Modifier::BOLD),
            "args must not be bold: {args:?}"
        );
    }

    #[test]
    fn test_tool_call_pending() {
        let block = ToolCallBlock::new("Read".into(), json!({"path": "main.rs"}), "tc1".into());
        let lines = block.to_lines(&p(), 10);
        let text = lines_text(&lines);
        assert!(text.contains("⦁"), "missing bullet prefix: {text}");
        assert!(text.contains("Read"), "missing tool name: {text}");
        assert!(text.contains("main.rs"), "missing path: {text}");
        // No space between tool name and args.
        assert!(text.contains("Read(main.rs)"), "unexpected space: {text}");
    }

    #[test]
    fn test_bash_with_timeout() {
        let mut block = ToolCallBlock::new(
            "Bash".into(),
            json!({"command": "ls -la", "timeout": 30}),
            "tc2".into(),
        );
        block.set_execution_timing(ToolExecutionTiming {
            elapsed_ms: 0,
            running: false,
            timeout_secs: Some(30.0),
        });
        block.set_result("file1\nfile2".into(), true);
        let text = lines_text(&block.to_lines(&p(), 10));
        assert!(text.contains("Bash"), "missing tool name: {text}");
        assert!(text.contains("ls -la"), "missing command: {text}");
        assert!(text.contains("/30s"), "missing timeout: {text}");
        assert!(text.contains("file1"), "missing result: {text}");
        // No space between tool name and args.
        assert!(text.contains("Bash(ls -la)"), "unexpected space: {text}");
    }

    #[test]
    fn test_bash_without_timeout() {
        let mut block = ToolCallBlock::new(
            "Bash".into(),
            json!({"command": "echo hello"}),
            "tc3".into(),
        );
        block.started_at = Some(Instant::now());
        block.set_result("hello".into(), true);
        let text = lines_text(&block.to_lines(&p(), 10));
        assert!(text.contains("Bash"), "missing tool name: {text}");
        assert!(text.contains("echo hello"), "missing command: {text}");
        assert!(
            !text.contains("/"),
            "should not have timeout separator: {text}"
        );
    }

    #[test]
    fn test_bash_timer_execution_anchored_keeps_timeout_denominator() {
        let mut block = ToolCallBlock::new(
            "Bash".into(),
            json!({"command": "ls -la", "timeout": 30}),
            "tc-exact".into(),
        );
        block.set_execution_timing(ToolExecutionTiming {
            elapsed_ms: 5_000,
            running: true,
            timeout_secs: Some(30.0),
        });
        let text = lines_text(&block.to_lines(&p(), 10));
        assert!(
            text.contains("5s/30s") || text.contains("6s/30s"),
            "expected exact elapsed with the denominator: {text}"
        );
        assert!(!text.contains('≤'), "no upper-bound marker here: {text}");
    }

    #[test]
    fn test_bash_timer_frozen_value_survives_rerender() {
        let mut block = ToolCallBlock::new(
            "Bash".into(),
            json!({"command": "sleep 1", "timeout": 300}),
            "tc-settle".into(),
        );
        block.set_execution_timing(ToolExecutionTiming {
            elapsed_ms: 2_750,
            running: false,
            timeout_secs: Some(300.0),
        });
        block.set_result("done".into(), true);

        let first = lines_text(&block.to_lines(&p(), 10));
        assert!(
            first.contains("2s/300s"),
            "expected server-measured duration: {first}"
        );

        assert!(block.started_at.is_none());
        let second = lines_text(&block.to_lines(&p(), 20));
        assert_eq!(
            first, second,
            "a re-render must show the captured runtime, not recompute it"
        );
    }

    #[test]
    fn test_bash_command_not_truncated() {
        let long_cmd = "echo ".to_string() + &"x".repeat(200);
        let block = ToolCallBlock::new(
            "Bash".into(),
            json!({"command": long_cmd.clone()}),
            "tc_cmd".into(),
        );
        let text = lines_text(&block.to_lines(&p(), 10));
        // Full command should be present (not truncated).
        assert!(text.contains(&long_cmd), "command should not be truncated");
    }

    #[test]
    fn test_bash_multiline_command() {
        let block = ToolCallBlock::new(
            "Bash".into(),
            json!({"command": "echo hello\necho world"}),
            "tc_ml".into(),
        );
        let text = lines_text(&block.to_lines(&p(), 10));
        assert!(
            text.contains("echo hello⏎echo world"),
            "multiline should be collapsed: {text}"
        );
    }

    #[test]
    fn test_bash_crlf_command() {
        let block = ToolCallBlock::new(
            "Bash".into(),
            json!({"command": "echo hello\r\necho world"}),
            "tc_crlf".into(),
        );
        let text = lines_text(&block.to_lines(&p(), 10));
        assert!(
            text.contains("echo hello⏎echo world"),
            "CRLF should be handled: {text}"
        );
        assert!(!text.contains('\r'), "no stray \\r: {text}");
    }

    #[test]
    fn test_read_success_no_result() {
        let mut block =
            ToolCallBlock::new("Read".into(), json!({"path": "/a/b/c.rs"}), "tc4".into());
        block.set_result("file contents here".into(), true);
        let text = lines_text(&block.to_lines(&p(), 10));
        assert!(text.contains("Read"), "missing tool name: {text}");
        assert!(
            !text.contains("file contents"),
            "result should be hidden: {text}"
        );
    }

    #[test]
    fn test_read_image_header_uses_basename() {
        let block = ToolCallBlock::new(
            "ReadImage".into(),
            json!({"path": "/Users/abiter/shots/retina-shot.png"}),
            "tc_ri1".into(),
        );
        let text = lines_text(&block.to_lines(&p(), 10));
        assert!(
            text.contains("ReadImage(retina-shot.png)"),
            "header must show the basename: {text}"
        );
        assert!(
            !text.contains("/Users/abiter"),
            "directories stay out of the header: {text}"
        );
    }

    #[test]
    fn test_read_image_basename_edges() {
        assert_eq!(read_image_basename("/abs/dir/shot.png"), "shot.png");
        assert_eq!(
            read_image_basename("/abs/dir/"),
            "dir",
            "trailing slash → POSIX basename"
        );
        assert_eq!(read_image_basename("C:\\Users\\x\\shot.png"), "shot.png");
        assert_eq!(read_image_basename("  /a/b/shot.png  "), "shot.png");
        assert_eq!(read_image_basename("/"), "");
        assert_eq!(read_image_basename("   "), "");
        assert_eq!(read_image_basename(""), "");
    }

    #[test]
    fn test_read_image_header_normalizes_backslashes_and_whitespace() {
        let block = ToolCallBlock::new(
            "ReadImage".into(),
            json!({"path": "  C:\\Users\\x\\shot.png  "}),
            "tc_ri5".into(),
        );
        let text = lines_text(&block.to_lines(&p(), 10));
        assert!(
            text.contains("ReadImage(shot.png)"),
            "windows path / padding normalized: {text}"
        );

        // 纯空白路径：没有可用末段 → 无括号、不渲染空白。
        let blank = ToolCallBlock::new("ReadImage".into(), json!({"path": "   "}), "tc_ri6".into());
        let text = lines_text(&blank.to_lines(&p(), 10));
        assert!(text.contains("ReadImage"), "missing tool name: {text}");
        assert!(
            !text.contains("ReadImage("),
            "blank path must not produce empty parens: {text}"
        );
    }

    #[test]
    fn test_read_image_success_shows_envelope() {
        let mut block = ToolCallBlock::new(
            "ReadImage".into(),
            json!({"path": "/tmp/shot.png"}),
            "tc_ri2".into(),
        );
        let envelope =
            "[image: /tmp/shot.png | png 2880x1800 | 2.4 MB | id 9f3c1a2b | mtime 1789000000]";
        block.set_result(envelope.into(), true);
        let text = lines_text(&block.to_lines(&p(), 10));
        assert!(
            text.contains(&format!("└ {envelope}")),
            "the single-line envelope must be visible: {text}"
        );
    }

    #[test]
    fn test_read_image_missing_path_has_no_parens() {
        let block = ToolCallBlock::new("ReadImage".into(), json!({}), "tc_ri3".into());
        let text = lines_text(&block.to_lines(&p(), 10));
        assert!(text.contains("ReadImage"), "missing tool name: {text}");
        assert!(
            !text.contains("()"),
            "empty parens should not appear: {text}"
        );
    }

    #[test]
    fn test_read_image_failure_truncated_like_other_tools() {
        let mut block = ToolCallBlock::new(
            "ReadImage".into(),
            json!({"path": "/tmp/x.png"}),
            "tc_ri4".into(),
        );
        let long_error = "error: not an image ".to_string() + &"x".repeat(100);
        block.set_result(long_error, false);
        let text = lines_text(&block.to_lines(&p(), 10));
        assert!(text.contains("error: not an image"), "{text}");
        assert!(text.contains("..."), "failure truncates: {text}");
    }

    #[test]
    fn test_write_success_no_result() {
        let mut block = ToolCallBlock::new(
            "Write".into(),
            json!({"path": "/a/b/c.rs", "content": "hello"}),
            "tc5".into(),
        );
        block.set_result("write: ok".into(), true);
        let text = lines_text(&block.to_lines(&p(), 10));
        assert!(
            !text.contains("write: ok"),
            "result should be hidden: {text}"
        );
    }

    #[test]
    fn test_tool_call_failed_truncated() {
        let mut block = ToolCallBlock::new("Bash".into(), json!({}), "tc6".into());
        let long_error = "error: ".to_string() + &"x".repeat(100);
        block.set_result(long_error, false);
        let text = lines_text(&block.to_lines(&p(), 10));
        assert!(text.contains("⦁"), "missing bullet prefix: {text}");
        assert!(text.contains("error:"), "missing error prefix: {text}");
        // Should be truncated.
        assert!(text.contains("..."), "should be truncated: {text}");
    }

    #[test]
    fn failed_preview_keeps_the_full_result_through_97_scalars() {
        for length in [0, 47, 50, 51, 96, 97, 98, 107, 120] {
            let original: String = "abcdefghijklmnopqrstuvwxyz"
                .chars()
                .cycle()
                .take(length)
                .collect();
            let expected = if length <= 97 {
                original.clone()
            } else {
                format!("{}...{}", &original[..47], &original[length - 47..])
            };
            assert_eq!(
                failed_result_preview(&original),
                expected,
                "length {length}"
            );
        }
    }

    #[test]
    fn failed_preview_counts_crlf_as_one_visible_character() {
        assert_eq!(failed_result_preview("\r\n甲\r乙\n\n丙\r\n"), "↵甲↵乙↵↵丙↵");
        assert_eq!(failed_result_preview("a\tb"), "a\tb");
        let prefix = "中".repeat(46);
        let at_limit = format!("{prefix}\r\n{}", "文".repeat(50));
        assert_eq!(
            failed_result_preview(&at_limit),
            format!("{prefix}↵{}", "文".repeat(50))
        );
        let over_limit = format!("{at_limit}!");
        assert_eq!(
            failed_result_preview(&over_limit),
            format!("{prefix}↵...{}!", "文".repeat(46))
        );
    }

    #[test]
    fn failed_ascii_preview_counts_line_breaks_at_both_cuts() {
        for middle_len in [3, 4, 5, 60] {
            let head = "a".repeat(46);
            let middle = "x".repeat(middle_len);
            let tail = "z".repeat(46);
            let ascii = format!("{head}\r\n{middle}\r\n{tail}");
            let normalized = format!("{head}↵{middle}↵{tail}");
            let expected = if normalized.chars().count() <= 97 {
                normalized.clone()
            } else {
                format!("{head}↵...↵{tail}")
            };
            assert_eq!(failed_result_preview(&ascii), expected);
            assert_eq!(failed_result_preview(&normalized), expected);
        }
    }

    #[test]
    fn failed_preview_excludes_graphemes_that_cross_a_cut() {
        for cluster in ["e\u{301}", "👩‍💻"] {
            let head = "甲".repeat(46);
            let tail = "乙".repeat(46);
            let middle = "x".repeat(60);
            let original = format!("{head}{cluster}{middle}{cluster}{tail}");
            assert_eq!(failed_result_preview(&original), format!("{head}...{tail}"));

            let head = "甲".repeat(47 - cluster.chars().count());
            let tail = "乙".repeat(47 - cluster.chars().count());
            let original = format!("{head}{cluster}{middle}{cluster}{tail}");
            assert_eq!(
                failed_result_preview(&original),
                format!("{head}{cluster}...{cluster}{tail}")
            );
        }
    }

    #[test]
    fn failed_preview_keeps_graphemes_formed_by_visible_line_breaks() {
        let head = "a".repeat(46);
        let tail = "z".repeat(46);
        let middle = "x".repeat(60);
        for (before, after) in [("", "\u{301}"), ("\u{600}", ""), ("\u{600}", "\u{301}")] {
            let expected = format!("{head}...{tail}");
            let normalized = format!("{head}{before}↵{after}{middle}{before}↵{after}{tail}");
            assert_eq!(failed_result_preview(&normalized), expected);
            for line_break in ["\n", "\r", "\r\n"] {
                let original = format!(
                    "{head}{before}{line_break}{after}{middle}{before}{line_break}{after}{tail}"
                );
                assert_eq!(failed_result_preview(&original), expected, "{original:?}");
            }
        }
    }

    #[test]
    fn failed_preview_handles_megabyte_results_without_copying_the_middle() {
        let head = "start".repeat(10);
        let tail = "final".repeat(10);
        for body in ["xxxx", "x\r\n\n", "é\r\n"] {
            let original = format!("{head}{}{tail}", body.repeat((1 << 20) / body.len()));
            let preview = failed_result_preview(&original);
            assert_eq!(preview, format!("{}...{}", &head[..47], &tail[3..]));
            assert!(preview.capacity() <= 4 * 97);
        }
        let unbroken_grapheme = format!("x{}", "\u{301}".repeat(1 << 19));
        assert_eq!(failed_result_preview(&unbroken_grapheme), "...");
    }

    /// `AskUserQuestion` deliberately has no renderer of its own: should an ask
    /// tool block ever be built (it cannot be — the projection and the replay
    /// both skip it), it degrades to the generic card instead of a tailored one.
    #[test]
    fn ask_user_question_falls_back_to_the_generic_renderer() {
        let block = ToolCallBlock::new(
            "AskUserQuestion".into(),
            json!({"questions": [{"id": "q1", "question": "Which?"}]}),
            "tc7".into(),
        );
        let text = lines_text(&block.to_lines(&p(), 10));
        assert!(
            text.contains("AskUserQuestion"),
            "missing tool name: {text}"
        );
    }

    #[test]
    fn test_glob_with_pattern() {
        let block = ToolCallBlock::new(
            "Glob".into(),
            json!({"path": "/Users/abiter/project", "pattern": "**/*.py"}),
            "tc9".into(),
        );
        let text = lines_text(&block.to_lines(&p(), 10));
        assert!(text.contains("Glob"), "missing tool name: {text}");
        assert!(text.contains("**/*.py"), "missing pattern: {text}");
    }

    #[test]
    fn test_glob_empty_path() {
        let block = ToolCallBlock::new(
            "Glob".into(),
            json!({"pattern": "**/*.py"}),
            "tc_glob_empty".into(),
        );
        let text = lines_text(&block.to_lines(&p(), 10));
        // Should show just the pattern, not "(, **/*.py)".
        assert!(
            !text.contains("(, "),
            "should not have leading comma: {text}"
        );
        assert!(
            text.contains("(**/*.py)"),
            "should show pattern only: {text}"
        );
    }

    #[test]
    fn test_grep_with_pattern() {
        let block = ToolCallBlock::new(
            "Grep".into(),
            json!({"path": ".", "pattern": "fn main"}),
            "tc10".into(),
        );
        let text = lines_text(&block.to_lines(&p(), 10));
        assert!(text.contains("Grep"), "missing tool name: {text}");
        assert!(text.contains("fn main"), "missing pattern: {text}");
    }

    #[test]
    fn test_todo_write_no_args() {
        let block = ToolCallBlock::new(
            "TodoWrite".into(),
            json!({"todos": [{"content": "test", "status": "pending"}]}),
            "tc11".into(),
        );
        let text = lines_text(&block.to_lines(&p(), 10));
        assert!(text.contains("TodoWrite"), "missing tool name: {text}");
        assert!(!text.contains("todos"), "should not show args: {text}");
    }

    #[test]
    fn test_fallback_generic() {
        let block = ToolCallBlock::new(
            "CustomTool".into(),
            json!({"foo": "bar", "baz": "qux"}),
            "tc12".into(),
        );
        let text = lines_text(&block.to_lines(&p(), 10));
        assert!(text.contains("CustomTool"), "missing tool name: {text}");
        assert!(text.contains("foo=bar"), "missing fallback args: {text}");
        // No double space between tool name and args.
        assert!(
            !text.contains("CustomTool  "),
            "double space detected: {text}"
        );
    }

    #[test]
    fn test_fallback_shows_every_arg() {
        // No per-name denylist: a `description` arg renders like any other
        // (it may be the tool's own field, not the auto-added slot).
        let block = ToolCallBlock::new(
            "CustomTool".into(),
            json!({"command": "ls", "description": "list files"}),
            "tc-desc".into(),
        );
        let text = lines_text(&block.to_lines(&p(), 10));
        assert!(text.contains("command=ls"), "missing fallback args: {text}");
        assert!(
            text.contains("description=list files"),
            "description must render: {text}"
        );
    }

    #[test]
    fn test_truncate_path_segments() {
        assert_eq!(
            truncate_path_segments(
                "/Users/abiter/Documents/ws/mine/OpenWing/libs/core/wing/tools/bash.py",
                6
            ),
            "OpenWing/libs/core/wing/tools/bash.py"
        );
        assert_eq!(truncate_path_segments("src/main.rs", 6), "src/main.rs");
        assert_eq!(truncate_path_segments("main.rs", 6), "main.rs");
        assert_eq!(truncate_path_segments("/a/b/c/d/e/f/g/h", 3), "f/g/h");
    }

    #[test]
    fn test_command_one_line() {
        assert_eq!(command_one_line("ls -la"), "ls -la");
        assert_eq!(
            command_one_line("echo hello\necho world"),
            "echo hello⏎echo world"
        );
        assert_eq!(
            command_one_line("echo hello\r\necho world"),
            "echo hello⏎echo world"
        );
    }

    #[test]
    fn test_truncate_by_chars_ascii() {
        assert_eq!(truncate_by_chars("hello", 10), "hello");
        assert_eq!(truncate_by_chars("hello world!", 8), "hello...");
    }

    #[test]
    fn test_truncate_by_chars_cjk_no_panic() {
        let cjk = "你好世界这是一段中文文本";
        let result = truncate_by_chars(cjk, 10);
        assert!(result.len() <= cjk.len());
        assert!(result.ends_with("..."));
    }

    #[test]
    fn test_edit_path_display() {
        let block = ToolCallBlock::new(
            "Edit".into(),
            json!({
                "path": "/Users/abiter/project/src/main.rs",
                "old_string": "old",
                "new_string": "new"
            }),
            "tc13".into(),
        );
        let text = lines_text(&block.to_lines(&p(), 10));
        assert!(text.contains("Edit"), "missing tool name: {text}");
        assert!(text.contains("main.rs"), "missing path: {text}");
        assert!(
            !text.contains("old_string"),
            "should not show old/new in header: {text}"
        );
        // No space between tool name and args.
        assert!(
            text.contains("Edit(") && !text.contains("Edit ("),
            "unexpected space before parens: {text}"
        );
    }

    #[test]
    fn test_result_prefix_consistency() {
        let mut block = ToolCallBlock::new("Bash".into(), json!({}), "tc14".into());
        block.set_result("line1\nline2\nline3".into(), true);
        let text = lines_text(&block.to_lines(&p(), 10));
        assert!(
            text.contains("└ line1"),
            "first line missing tree prefix: {text}"
        );
    }

    #[test]
    fn test_empty_args_graceful() {
        // No args at all — should not panic, degrade gracefully.
        let block = ToolCallBlock::new("Read".into(), json!({}), "tc15".into());
        let text = lines_text(&block.to_lines(&p(), 10));
        assert!(text.contains("Read"), "missing tool name: {text}");
        // Empty path → no parens, just "Read".
        assert!(
            !text.contains("()"),
            "empty parens should not appear: {text}"
        );
    }

    #[test]
    fn test_streaming_status_hollow_bullet() {
        let mut block = ToolCallBlock::new(
            "Edit".into(),
            json!({"path": "src/main.rs"}),
            "tc_s1".into(),
        );
        block.status = ToolStatus::Streaming;
        let text = lines_text(&block.to_lines(&p(), 10));
        assert!(
            text.contains("◌"),
            "streaming should use hollow bullet: {text}"
        );
        assert!(
            !text.contains("⦁"),
            "streaming should not use solid bullet: {text}"
        );
        assert!(text.contains("Edit"), "missing tool name: {text}");
    }

    #[test]
    fn test_pending_status_solid_bullet() {
        let block = ToolCallBlock::new(
            "Edit".into(),
            json!({"path": "src/main.rs"}),
            "tc_s2".into(),
        );
        let text = lines_text(&block.to_lines(&p(), 10));
        assert!(
            text.contains("⦁"),
            "pending should use solid bullet: {text}"
        );
        assert!(
            !text.contains("◌"),
            "pending should not use hollow bullet: {text}"
        );
    }

    #[test]
    fn test_append_args_fragment() {
        let mut block = ToolCallBlock::new_streaming("Bash".into(), "tc_s3".into());
        // Fragments accumulate in O(1); the parse waits for the frame
        // boundary — nothing is visible to readers until the flush.
        block.append_args_fragment(r#"{"command": "ls"#);
        assert!(block.args_dirty);
        block.flush_pending_args(crate::config::SyntaxTheme::Dark);
        assert!(!block.args_dirty);
        let text = lines_text(&block.to_lines(&p(), 10));
        assert!(
            text.contains("ls"),
            "partial args should be visible: {text}"
        );

        block.append_args_fragment(r#" -la"}"#);
        block.flush_pending_args(crate::config::SyntaxTheme::Dark);
        assert_eq!(block.tool_args["command"], "ls -la");
    }

    /// The acceptance counter for the O(1) contract: appends never parse;
    /// a flush parses exactly once; an idle flush (no new fragments) does
    /// nothing. This is what keeps `parse_streaming_json` at ≤ frames per
    /// cell instead of one call per fragment.
    #[test]
    fn test_append_is_o1_and_parses_once_per_flush() {
        let mut block = ToolCallBlock::new_streaming("Write".into(), "tc_s6".into());
        for _ in 0..100 {
            block.append_args_fragment(r#"{"path": "/tmp/f", "content": "x"#);
        }
        assert_eq!(block.args_parse_count, 0, "appends must not parse");

        assert!(block.flush_pending_args(crate::config::SyntaxTheme::Dark));
        assert_eq!(block.args_parse_count, 1);
        assert!(
            !block.flush_pending_args(crate::config::SyntaxTheme::Dark),
            "idle flush must be a no-op"
        );
        assert_eq!(block.args_parse_count, 1);

        block.append_args_fragment("y");
        block.flush_pending_args(crate::config::SyntaxTheme::Dark);
        assert_eq!(block.args_parse_count, 2, "one parse per frame with data");
    }

    #[test]
    fn test_set_final_args_releases_buffer() {
        let mut block = ToolCallBlock::new_streaming("Bash".into(), "tc_s5".into());
        block.append_args_fragment(r#"{"command": "ls"#);
        assert!(!block.args_buffer.is_empty());

        block.set_final_args(json!({"command": "ls -la"}));
        assert!(
            block.args_buffer.is_empty(),
            "streaming buffer should be released"
        );
        assert_eq!(block.tool_args["command"], "ls -la");
    }

    #[test]
    fn test_write_streaming_highlight() {
        let mut block = ToolCallBlock::new_streaming("Write".into(), "tc_s4".into());
        // Simulate streaming via raw fragments (backend sends unparsed text).
        block.append_args_fragment(r#"{"path": "/tmp/test.py", "content": "def main"#);
        block.append_args_fragment(r#"():\n    print('hello')"}"#);
        block.flush_pending_args(crate::config::SyntaxTheme::Dark);
        let text = lines_text(&block.to_lines(&p(), 30));
        assert!(text.contains("Write"), "missing tool name: {text}");
        assert!(
            text.contains("◌"),
            "streaming should use hollow bullet: {text}"
        );
        // Content should be rendered (highlighted or plain)
        assert!(
            text.contains("def main()") || text.contains("print"),
            "streaming content should be visible: {text}"
        );
    }

    #[test]
    fn test_stream_highlight_cache_incremental() {
        // First update: full build
        let cache =
            WriteHighlightCache::update(None, "/tmp/test.py", "line1\nline2", SyntaxTheme::Dark);
        assert!(cache.is_some());
        let cache = cache.unwrap();
        assert_eq!(cache.highlighted_lines.len(), 2);

        // Incremental update: append a line
        let cache2 = WriteHighlightCache::update(
            Some(cache),
            "/tmp/test.py",
            "line1\nline2\nline3",
            SyntaxTheme::Dark,
        );
        assert!(cache2.is_some());
        let cache2 = cache2.unwrap();
        assert_eq!(cache2.highlighted_lines.len(), 3);

        // No change
        let cache3 = WriteHighlightCache::update(
            Some(cache2.clone()),
            "/tmp/test.py",
            "line1\nline2\nline3",
            SyntaxTheme::Dark,
        );
        assert!(cache3.is_some());
        assert_eq!(cache3.unwrap().highlighted_lines.len(), 3);
    }

    #[test]
    fn test_stream_highlight_cache_unknown_ext() {
        // Unknown extension → falls back to plain text (lang=""), still renders.
        let cache = WriteHighlightCache::update(
            None,
            "/tmp/file.xyz_unknown",
            "content",
            SyntaxTheme::Dark,
        );
        assert!(cache.is_some());
        let cache = cache.unwrap();
        assert_eq!(cache.highlighted_lines.len(), 1);
        assert_eq!(cache.lang, "");
    }

    #[test]
    fn test_stream_highlight_cache_empty_path_fallback() {
        // Empty path (LLM emits content before path) → plain text fallback.
        let cache = WriteHighlightCache::update(None, "", "line1\nline2", SyntaxTheme::Dark);
        assert!(cache.is_some());
        let cache = cache.unwrap();
        assert_eq!(cache.highlighted_lines.len(), 2);
        assert_eq!(cache.lang, "");

        // When real path arrives, lang mismatch triggers full rebuild.
        let cache2 = WriteHighlightCache::update(
            Some(cache),
            "/tmp/t.py",
            "line1\nline2\nline3",
            SyntaxTheme::Dark,
        );
        assert!(cache2.is_some());
        let cache2 = cache2.unwrap();
        assert_ne!(cache2.lang, ""); // Now has real syntax
        assert_eq!(cache2.highlighted_lines.len(), 3);
    }

    #[test]
    fn test_stream_highlight_cache_trailing_newline() {
        // P0 regression: trailing '\n' must produce an extra empty line
        let cache = WriteHighlightCache::update(None, "/tmp/t.py", "line1\n", SyntaxTheme::Dark);
        assert!(cache.is_some());
        let cache = cache.unwrap();
        // "line1\n".split('\n') → ["line1", ""] → 2 lines
        assert_eq!(cache.highlighted_lines.len(), 2);

        // Incremental: append after trailing newline
        let cache2 =
            WriteHighlightCache::update(Some(cache), "/tmp/t.py", "line1\nl", SyntaxTheme::Dark);
        assert!(cache2.is_some());
        let cache2 = cache2.unwrap();
        // Should be ["line1", "l"] — NOT ["line1l"]
        assert_eq!(cache2.highlighted_lines.len(), 2);
        assert_eq!(cache2.last_line_raw, "l");
    }

    #[test]
    fn test_stream_highlight_cache_crlf() {
        // CRLF content: \r should be stripped
        let cache =
            WriteHighlightCache::update(None, "/tmp/t.py", "line1\r\nline2\r\n", SyntaxTheme::Dark);
        assert!(cache.is_some());
        let cache = cache.unwrap();
        // "line1\r\nline2\r\n".split('\n') → ["line1\r", "line2\r", ""] → 3 lines
        assert_eq!(cache.highlighted_lines.len(), 3);
        assert_eq!(cache.last_line_raw, "");

        // Incremental after CRLF
        let cache2 = WriteHighlightCache::update(
            Some(cache),
            "/tmp/t.py",
            "line1\r\nline2\r\nx",
            SyntaxTheme::Dark,
        );
        assert!(cache2.is_some());
        let cache2 = cache2.unwrap();
        assert_eq!(cache2.highlighted_lines.len(), 3);
        assert_eq!(cache2.last_line_raw, "x");
    }

    // ── Edit streaming tests ─────────────────────────────────────

    #[test]
    fn test_edit_streaming_old_string_only() {
        let mut block = ToolCallBlock::new_streaming("Edit".into(), "tc_e1".into());
        stream_args(
            &mut block,
            r#"{"path": "src/main.rs", "old_string": "fn old() {\n    println!(\"old\");\n}"#,
        );
        let text = lines_text(&block.to_lines(&p(), 10));
        assert!(text.contains("◌"), "streaming bullet: {text}");
        assert!(text.contains("Edit(src/main.rs)"), "header: {text}");
        assert!(text.contains("- fn old()"), "old_string line: {text}");
        assert!(text.contains("- }"), "old_string last line: {text}");
        // No new_string yet — no "+ " prefixed lines.
        assert!(!text.contains("+ fn"), "no new_string yet: {text}");
    }

    #[test]
    fn test_edit_streaming_both_strings() {
        let mut block = ToolCallBlock::new_streaming("Edit".into(), "tc_e2".into());
        stream_args(
            &mut block,
            r#"{"path": "src/main.rs", "old_string": "fn old() {}", "new_string": "fn new() {\n    todo!()\n}"#,
        );
        let text = lines_text(&block.to_lines(&p(), 10));
        assert!(text.contains("- fn old() {}"), "old_string: {text}");
        assert!(text.contains("+ fn new()"), "new_string first line: {text}");
        assert!(text.contains("+ }"), "new_string last line: {text}");
    }

    /// Streaming preview rows use the same add/delete tints as the final
    /// DiffView: the `-` row on the delete tint, the `+` row on the add tint
    /// (code text keeps its syntax colors).
    #[test]
    fn test_edit_streaming_rows_are_tinted() {
        let mut block = ToolCallBlock::new_streaming("Edit".into(), "tc_tint".into());
        stream_args(
            &mut block,
            r#"{"path": "src/main.rs", "old_string": "fn old() {}", "new_string": "fn new() {}"}"#,
        );
        let palette = p();
        let lines = block.to_lines(&palette, 10);

        let del = lines
            .iter()
            .find(|l| l.to_string().contains("- fn old()"))
            .expect("delete row");
        let add = lines
            .iter()
            .find(|l| l.to_string().contains("+ fn new()"))
            .expect("add row");

        assert!(
            del.spans
                .iter()
                .all(|s| s.style.bg == Some(palette.diff_del_bg)),
            "delete row not tinted: {:?}",
            del.spans.iter().map(|s| s.style.bg).collect::<Vec<_>>()
        );
        assert!(
            add.spans
                .iter()
                .all(|s| s.style.bg == Some(palette.diff_add_bg)),
            "add row not tinted: {:?}",
            add.spans.iter().map(|s| s.style.bg).collect::<Vec<_>>()
        );
        // Syntax colors survive on the tinted content span.
        assert!(
            add.spans.iter().skip(2).any(|s| s.style.fg.is_some()),
            "no syntax colors on the add row"
        );
    }

    #[test]
    fn test_edit_streaming_new_string_only() {
        // LLM might emit new_string before old_string.
        let mut block = ToolCallBlock::new_streaming("Edit".into(), "tc_e3".into());
        stream_args(&mut block, r#"{"path": "a.rs", "new_string": "hello world"#);
        let text = lines_text(&block.to_lines(&p(), 10));
        assert!(
            text.contains("+ hello world"),
            "new_string without old: {text}"
        );
        // No old_string lines (no "- " prefixed content lines).
        assert!(!text.contains("- hello"), "no old_string lines: {text}");
    }

    #[test]
    fn test_edit_streaming_old_string_collapse() {
        // old_string > 8 lines should collapse.
        let old_lines: Vec<String> = (1..=12).map(|i| format!("line {i}")).collect();
        let old_string = old_lines.join("\n");
        let fragment = format!(
            r#"{{"path": "a.rs", "old_string": "{}"}}"#,
            old_string.replace('\n', "\\n")
        );
        let mut block = ToolCallBlock::new_streaming("Edit".into(), "tc_e4".into());
        stream_args(&mut block, &fragment);
        let text = lines_text(&block.to_lines(&p(), 10));
        assert!(text.contains("⋮"), "should collapse: {text}");
        assert!(text.contains("- line 1"), "head kept: {text}");
        assert!(text.contains("- line 12"), "tail kept: {text}");
        assert!(!text.contains("- line 5"), "middle hidden: {text}");
    }

    #[test]
    fn test_edit_streaming_disappears_on_pending() {
        let mut block = ToolCallBlock::new_streaming("Edit".into(), "tc_e5".into());
        stream_args(
            &mut block,
            r#"{"path": "a.rs", "old_string": "old", "new_string": "new"#,
        );
        // Streaming: preview visible.
        let text = lines_text(&block.to_lines(&p(), 10));
        assert!(text.contains("- old"), "visible during streaming: {text}");

        // Transition to Pending (ToolCall event arrives).
        block.set_final_args(json!({"path": "a.rs", "old_string": "old", "new_string": "new"}));
        // Caches are released.
        assert!(block.edit_old_lines.is_empty(), "old_lines cleared");
        assert!(block.stream_highlight.is_none(), "highlight cleared");
        let text = lines_text(&block.to_lines(&p(), 10));
        assert!(
            !text.contains("- old"),
            "preview gone after pending: {text}"
        );
        assert!(
            !text.contains("+ new"),
            "preview gone after pending: {text}"
        );
    }

    #[test]
    fn test_edit_streaming_trailing_newline_consistency() {
        // old_string and new_string with trailing \n should produce symmetric lines.
        let mut block = ToolCallBlock::new_streaming("Edit".into(), "tc_e6".into());
        stream_args(
            &mut block,
            r#"{"path": "a.rs", "old_string": "a\n", "new_string": "b\n"}"#,
        );
        let text = lines_text(&block.to_lines(&p(), 10));
        // Both use split('\n'): "a\n" → ["a", ""], "b\n" → ["b", ""]
        let old_count = text.matches("- ").count();
        let new_count = text.matches("+ ").count();
        assert_eq!(old_count, new_count, "symmetric lines: {text}");
        assert_eq!(old_count, 2, "trailing newline produces 2 lines: {text}");
    }

    #[test]
    fn test_edit_streaming_crlf() {
        // CRLF in old_string: \r should be stripped.
        let mut block = ToolCallBlock::new_streaming("Edit".into(), "tc_e7".into());
        stream_args(
            &mut block,
            r#"{"path": "a.rs", "old_string": "line1\r\nline2\r\n"}"#,
        );
        let text = lines_text(&block.to_lines(&p(), 10));
        assert!(text.contains("- line1"), "CRLF stripped: {text}");
        assert!(text.contains("- line2"), "CRLF stripped: {text}");
        assert!(!text.contains('\r'), "no stray \\r: {text}");
    }

    // ── TodoWrite streaming tests ────────────────────────────────

    #[test]
    fn test_todo_streaming_partial_items() {
        let mut block = ToolCallBlock::new_streaming("TodoWrite".into(), "tc_t1".into());
        stream_args(
            &mut block,
            r#"{"todos": [{"content": "task 1", "status": "completed"}, {"content": "task 2", "status": "in_progress", "activeForm": "Doing task 2"}"#,
        );
        let text = lines_text(&block.to_lines(&p(), 10));
        assert!(text.contains("◌"), "streaming bullet: {text}");
        assert!(text.contains("TodoWrite"), "tool name: {text}");
        assert!(text.contains("✓"), "completed icon: {text}");
        assert!(text.contains("task 1"), "completed content: {text}");
        assert!(text.contains("●"), "in_progress icon: {text}");
        assert!(text.contains("Doing task 2"), "activeForm: {text}");
    }

    #[test]
    fn test_todo_streaming_header_stats() {
        let mut block = ToolCallBlock::new_streaming("TodoWrite".into(), "tc_t2".into());
        stream_args(
            &mut block,
            r#"{"todos": [{"content": "a", "status": "completed"}, {"content": "b", "status": "pending"}, {"content": "c", "status": "in_progress"}]}"#,
        );
        let text = lines_text(&block.to_lines(&p(), 10));
        // 3 items, 2 open (pending + in_progress are both "open").
        assert!(text.contains("(3 items · 2 open)"), "header stats: {text}");
    }

    #[test]
    fn test_todo_streaming_disappears_on_pending() {
        let mut block = ToolCallBlock::new_streaming("TodoWrite".into(), "tc_t3".into());
        stream_args(
            &mut block,
            r#"{"todos": [{"content": "x", "status": "pending"}]}"#,
        );
        let text = lines_text(&block.to_lines(&p(), 10));
        assert!(text.contains("○"), "visible during streaming: {text}");

        block.set_final_args(json!({"todos": [{"content": "x", "status": "pending"}]}));
        assert!(block.todo_stream.is_none(), "todo_stream cleared");
        let text = lines_text(&block.to_lines(&p(), 10));
        assert!(!text.contains("○"), "preview gone after pending: {text}");
    }

    #[test]
    fn test_todo_streaming_empty_todos() {
        let mut block = ToolCallBlock::new_streaming("TodoWrite".into(), "tc_t4".into());
        stream_args(&mut block, r#"{"todos": ["#);
        let text = lines_text(&block.to_lines(&p(), 10));
        // No items yet — just header, no crash.
        assert!(text.contains("TodoWrite"), "tool name: {text}");
    }
}
