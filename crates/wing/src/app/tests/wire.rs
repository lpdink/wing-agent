//! The wire contract of the frames this app draws.
//!
//! `App::draw` renders the whole TUI into one buffer and hands it to
//! `tui::draw_frame`, which normalizes it (see [`crate::ui::emoji_width`])
//! before ratatui diffs it against the previous frame. Both halves matter: the
//! pass is what keeps a VS16 emoji from shifting a row on the terminal — the
//! `vs16_row_drift` integration probe locks the shape — and `App::draw` is the
//! path every frame of this frontend takes, so a cell that reaches the backend
//! from here has been normalized.
//!
//! What the pass leaves alone (plain CJK and narrow text, cells another pass
//! owns) is locked where a buffer is cheap to build: the pass's own unit tests
//! and the probe's control scenarios.

use super::support::*;
use crate::ui::chat_view::ChatCell;

/// The emoji of the regression: a base character plus `U+FE0F`, two columns.
const EMOJI: &str = "⚠️";

/// Every cell of the last frame whose symbol carries a variation selector, with
/// its column and row.
fn emoji_cells(terminal: &ratatui::Terminal<ratatui::backend::TestBackend>) -> Vec<(u16, u16)> {
    let buf = terminal.backend().buffer();
    (buf.area.y..buf.area.bottom())
        .flat_map(|y| (buf.area.x..buf.area.right()).map(move |x| (x, y)))
        .filter(|&(x, y)| buf[(x, y)].symbol().contains('\u{FE0F}'))
        .collect()
}

#[test]
fn test_a_drawn_frame_pins_the_wide_emoji_it_sends() {
    let mut app = test_app();
    app.clear_welcome();
    app.chat
        .push(ChatCell::AssistantMessage(format!("A{EMOJI}世界")));
    let mut terminal = test_terminal(40, 8);
    draw(&mut app, &mut terminal);

    let emoji = emoji_cells(&terminal);
    assert_eq!(emoji.len(), 1, "one emoji in the frame, got {emoji:?}");
    let (x, y) = emoji[0];
    let cell = &terminal.backend().buffer()[(x, y)];
    assert_eq!(cell.symbol(), EMOJI);
    assert_eq!(
        cell.diff_option,
        ratatui::buffer::CellDiffOption::ForcedWidth(
            std::num::NonZeroU16::new(2).expect("two columns")
        ),
        "the cell the backend writes declares the width the terminal advances"
    );
}

#[test]
fn diff_grapheme_frames_match_live_and_replay_after_resize() {
    use crate::protocol::{EventMeta, WingEvent};
    use serde_json::json;

    let path = "data.zzzq";
    let tool_call_id = "write-diff";
    let created_at = "2026-01-01T00:00:00";
    let meta = EventMeta {
        created_at: created_at.into(),
        session_id: None,
        request_id: "r".into(),
    };

    let a = "a".repeat(28);
    let a_edge = format!("{a}👩‍💻");
    let a_full = format!("{a_edge}{}", "b".repeat(29));
    let b = "a".repeat(29);
    let b_edge = format!("{b}⚠️");
    let b_full = format!("{b_edge}X");
    let katakana_emoji = format!("{}ｶﾞｶﾞ👩‍💻", "a".repeat(23));
    let katakana_emoji_full = format!("{katakana_emoji}   ");
    let katakana_ascii = format!("{}ｶﾞX", "a".repeat(26));
    let katakana_ascii_full = format!("{katakana_ascii}  ");
    for (text, narrow, one_wider) in [
        (
            &a_full,
            vec![a_edge.clone(), "b".repeat(29)],
            vec![format!("{a_edge}b"), "b".repeat(28)],
        ),
        (
            &b_full,
            vec![b, format!("{EMOJI}X")],
            vec![b_edge, "X".into()],
        ),
        (
            &katakana_emoji_full,
            vec![katakana_emoji.clone()],
            vec![katakana_emoji],
        ),
        (
            &katakana_ascii_full,
            vec![katakana_ascii],
            vec![katakana_ascii_full.clone()],
        ),
    ] {
        let mut live = test_app();
        live.clear_welcome();
        live.handle_event(WingEvent::ToolCall {
            tool_name: "Write".into(),
            tool_args: json!({"path": path}),
            tool_call_id: tool_call_id.into(),
            meta: meta.clone(),
        });
        live.handle_event(WingEvent::DiffContent {
            path: path.into(),
            old_text: None,
            new_text: text.clone(),
            old_start_line: 1,
            new_start_line: 1,
            tool_call_id: tool_call_id.into(),
            meta: meta.clone(),
        });
        let mut replay = test_app();
        replay.handle_event(sync_event(
            vec![
                json!({"role": "assistant", "content": "", "tool_calls": [
                    {"id": tool_call_id, "name": "Write", "arguments": {"path": path}}
                ]}),
                json!({"role": "tool", "tool_call_id": tool_call_id, "content": "ok"}),
            ],
            None,
            vec![],
            vec![json!({
                "type": "diff_content", "old_start_line": 1, "new_start_line": 1,
                "path": path, "created_at": created_at, "request_id": "r",
                "new_text": text, "tool_call_id": tool_call_id,
            })],
            None,
        ));
        let height = 24;
        let mut live_terminal = test_terminal(42, height);
        let mut replay_terminal = test_terminal(42, height);
        let mut original = None;
        for (width, bodies) in [
            (40, narrow.as_slice()),
            (41, one_wider.as_slice()),
            (80, std::slice::from_ref(text)),
            (40, narrow.as_slice()),
        ] {
            live_terminal.backend_mut().resize(width + 2, height);
            replay_terminal.backend_mut().resize(width + 2, height);
            draw(&mut live, &mut live_terminal);
            draw(&mut replay, &mut replay_terminal);
            let live_region = diff_frame_region(&live, &live_terminal, width, bodies);
            let replay_region = diff_frame_region(&replay, &replay_terminal, width, bodies);
            assert_eq!(
                live_region, replay_region,
                "live and replay at {width} columns"
            );
            if width == 40 {
                if let Some(original) = &original {
                    assert_eq!(
                        &live_region, original,
                        "the round trip restores the diff frame"
                    );
                } else {
                    original = Some(live_region);
                }
            }
        }
    }
}

fn diff_frame_region(
    app: &crate::app::App,
    terminal: &ratatui::Terminal<ratatui::backend::TestBackend>,
    width: u16,
    bodies: &[String],
) -> Vec<ratatui::buffer::Cell> {
    use ratatui::buffer::CellWidth;
    use unicode_segmentation::UnicodeSegmentation;

    let area = app.chat.geometry().area;
    assert_eq!(area.width, width);
    let buf = terminal.backend().buffer();
    let start = (area.top()..area.bottom())
        .find(|&y| buf[(area.x + 2, y)].symbol() == "┌" && buf[(area.x + 5, y)].symbol() == "d")
        .expect("diff frame for data.zzzq");
    assert_eq!(buf[(area.x + 8, start + 2)].symbol(), "+");
    for (i, body) in bodies.iter().enumerate() {
        let y = start + 2 + i as u16;
        let prefix = if i == 0 { "    1 │ + " } else { "          " };
        let expected = format!("{prefix}{body}");
        let mut x = area.x;
        let tint = buf[(x, y)].bg;
        assert_eq!(tint, crate::config::ThemePalette::default().diff_add_bg);
        for grapheme in expected.graphemes(true) {
            let cell = &buf[(x, y)];
            assert_eq!(cell.symbol(), grapheme, "({x}, {y}) at width {width}");
            assert_eq!(cell.bg, tint, "({x}, {y}) at width {width}");
            x += grapheme.cell_width();
        }
        assert!(x <= area.right());
        for x in x..area.right() {
            assert_eq!(buf[(x, y)].symbol(), " ");
            assert_eq!(buf[(x, y)].bg, tint);
        }
    }
    let footer = start + 2 + bodies.len() as u16;
    assert_eq!(buf[(area.x + 2, footer)].symbol(), "└");
    (start..=footer)
        .flat_map(|y| (area.left()..area.right()).map(move |x| buf[(x, y)].clone()))
        .collect()
}
