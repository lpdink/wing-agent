use super::*;
use ratatui::{Terminal, backend::TestBackend};

fn numbered_lines(count: usize) -> Vec<String> {
    (0..count)
        .map(|index| {
            format!(
                "{index:03}-{}",
                ((b'A' + (index % 26) as u8) as char).to_string().repeat(6)
            )
        })
        .collect()
}

fn numbered_rows(app: &App, terminal: &Terminal<TestBackend>) -> Vec<(usize, u16)> {
    let band = app.chat.geometry().area;
    let buffer = terminal.backend().buffer();
    (band.y..band.bottom())
        .filter_map(|y| {
            let text: String = (band.x..band.right())
                .map(|x| buffer[(x, y)].symbol())
                .collect();
            let (index, _) = text.trim_start().split_once('-')?;
            Some((index.parse().ok()?, y))
        })
        .collect()
}

fn assert_copy(app: &mut App, lines: &[String], start: usize, end: usize) {
    match app.drain_intents().as_slice() {
        [AppIntent::CopyToClipboard(text)] => assert_eq!(text, &lines[start..=end].join("\n")),
        other => panic!("expected one copy of {start}–{end}, got {other:?}"),
    }
    assert_finished(app);
}

fn assert_finished(app: &App) {
    assert!(!app.selection.is_press_active());
    assert_eq!(app.selection.deadline(), None);
    assert_eq!(app.selection.auto_scroll(), 0);
    assert!(!app.chat.is_follow_frozen());
    assert_eq!(app.chat.retained_selection_usage(), (0, 0));
}

#[test]
fn copies_every_drawn_line_in_both_directions() {
    let lines = numbered_lines(100);
    for down in [true, false] {
        for steps in [0, 1, 3, 6, 18] {
            let mut app = test_app();
            app.clear_welcome();
            app.chat
                .push(ChatCell::UserMessage(lines.join("\n").into()));
            let mut terminal = test_terminal(60, 16);
            draw(&mut app, &mut terminal);
            app.chat.scroll_up(35);
            draw(&mut app, &mut terminal);
            let band = app.chat.geometry().area;
            let initial = numbered_rows(&app, &terminal);
            let (first, first_y) = initial[0];
            let (last, last_y) = *initial.last().unwrap();
            assert_eq!((first_y, last_y), (band.y, band.bottom() - 1));
            let left = band.x;
            let right = band.right() - 1;
            let (anchor, edge) = if down {
                ((left, first_y), (right, last_y))
            } else {
                ((right, last_y), (left, first_y))
            };
            app.handle_mouse(press(anchor));
            app.handle_mouse(drag(edge));
            draw(&mut app, &mut terminal);
            assert!(!reversed_cells(&terminal).is_empty());
            for _ in 0..steps {
                assert!(app.tick_selection_autoscroll());
                draw(&mut app, &mut terminal);
            }
            app.handle_mouse(release(edge));
            if down {
                assert_copy(&mut app, &lines, first, last + steps);
            } else {
                assert_copy(&mut app, &lines, first - steps, last);
            }
        }
    }
}

fn fixture_meta() -> crate::protocol::EventMeta {
    crate::protocol::EventMeta {
        created_at: "2026-01-01T00:00:00Z".into(),
        session_id: Some("test-session".into()),
        request_id: "selection-fixture".into(),
    }
}

fn fixture(lines: &[String], cards: &[Option<&str>]) -> App {
    use serde_json::json;

    let mut app = test_app();
    app.clear_welcome();
    let mut messages = Vec::new();
    for (index, result) in cards.iter().enumerate() {
        let id = format!("card-{index}");
        messages.push(json!({"role":"assistant", "content":"", "tool_calls":[
            {"id":id,"name":"Bash","arguments":{"command":"fixture"}}
        ]}));
        if let Some(result) = result {
            messages.push(json!({"role":"tool","tool_call_id":id,"content":result}));
        }
    }
    messages.push(json!({"role":"user","content":lines.join("\n")}));
    messages.push(json!({"role":"assistant","content":"Tail"}));
    app.handle_event(sync_event(messages, None, vec![], vec![], None));
    app.drain_intents();
    app
}

fn update_card(app: &mut App, index: usize, result: &str) {
    use crate::protocol::WingEvent;

    app.handle_event(WingEvent::ToolCallResult {
        tool_name: "Bash".into(),
        tool_args: serde_json::json!({"command":"fixture"}),
        tool_call_id: format!("card-{index}"),
        tool_result: result.into(),
        tool_success: true,
        tool_media: vec![],
        model: String::new(),
        meta: fixture_meta(),
    });
}

fn scroll_to_first(app: &mut App, terminal: &mut Terminal<TestBackend>, first: usize) {
    draw(app, terminal);
    let initial = numbered_rows(app, terminal)[0].0;
    assert!(initial >= first);
    app.chat.scroll_up(initial - first);
    draw(app, terminal);
    assert_eq!(numbered_rows(app, terminal)[0].0, first);
}

fn cross_seven_rows(app: &mut App, terminal: &mut Terminal<TestBackend>, down: bool) -> (u16, u16) {
    scroll_to_first(app, terminal, 73);
    let band = app.chat.geometry().area;
    let left = band.x;
    let right = band.right() - 1;
    let top = band.y;
    let bottom = band.bottom() - 1;
    let (anchor, edge) = if down {
        ((left, top), (right, bottom))
    } else {
        ((right, bottom), (left, top))
    };
    app.handle_mouse(press(anchor));
    app.handle_mouse(drag(edge));
    draw(app, terminal);
    for _ in 0..7 {
        assert!(app.tick_selection_autoscroll());
        draw(app, terminal);
    }
    assert_eq!(app.chat.retained_selection_usage().0, 7);
    let stop = if down {
        (right, top + 8)
    } else {
        (left, top + 2)
    };
    app.handle_mouse(drag(stop));
    draw(app, terminal);
    stop
}

fn assert_cancelled(app: &mut App, terminal: &mut Terminal<TestBackend>, stop: (u16, u16)) {
    assert_finished(app);
    let toast = app.toast.as_ref().expect("selection failure toast");
    assert!(toast.message.contains("Nothing copied"));
    let expires = toast.deadline();
    draw(app, terminal);
    assert!(reversed_cells(terminal).is_empty());
    let buffer = terminal.backend().buffer();
    let toast_visible = (0..buffer.area.height).any(|y| {
        let row: String = (0..buffer.area.width)
            .map(|x| buffer[(x, y)].symbol())
            .collect();
        row.contains("Nothing copied") || row.contains("Not copied")
    });
    assert!(
        toast_visible,
        "drawn toast must explain that nothing was copied"
    );
    app.handle_mouse(release(stop));
    assert_eq!(app.toast.as_ref().unwrap().deadline(), expires);
    assert!(app.drain_intents().is_empty());
}

#[test]
fn preceding_reflow_aborts_before_draw_or_release() {
    let lines = numbered_lines(100);
    for (initial, replacement, growth) in [(None, "a\nb", 2), (Some("a\nb\nc"), "z", -2)] {
        let mut control = fixture(&lines, &[initial]);
        let mut terminal = test_terminal(60, 16);
        scroll_to_first(&mut control, &mut terminal, 80);
        let before = control.chat.content_height();
        let guard = control.selection_fingerprint(SelectionRegion::Chat);
        update_card(&mut control, 0, replacement);
        draw(&mut control, &mut terminal);
        assert_eq!(
            control.chat.content_height(),
            before.saturating_add_signed(growth)
        );
        assert_eq!(
            numbered_rows(&control, &terminal)[0].0,
            80_usize.saturating_add_signed(-growth)
        );
        assert_eq!(control.selection_fingerprint(SelectionRegion::Chat), guard);

        for draw_first in [false, true] {
            let mut app = fixture(&lines, &[initial]);
            let stop = cross_seven_rows(&mut app, &mut terminal, true);
            assert_eq!(numbered_rows(&app, &terminal)[0].0, 80);
            let guard = app.selection_fingerprint(SelectionRegion::Chat);
            let offset = app.chat.scroll_position();
            update_card(&mut app, 0, replacement);
            assert_eq!(app.selection_fingerprint(SelectionRegion::Chat), guard);
            assert_eq!(app.chat.scroll_position(), offset);
            if draw_first {
                draw(&mut app, &mut terminal);
            }
            app.handle_mouse(release(stop));
            assert_cancelled(&mut app, &mut terminal, stop);
            app.clear_toast();
            draw(&mut app, &mut terminal);
            let band = app.chat.geometry().area;
            let (index, y) = numbered_rows(&app, &terminal)[5];
            app.handle_mouse(press((band.x, y)));
            app.handle_mouse(drag((band.right() - 1, y)));
            draw(&mut app, &mut terminal);
            app.handle_mouse(release((band.right() - 1, y)));
            assert_copy(&mut app, &lines, index, index);
        }
    }
}

#[test]
fn unchanged_total_and_reverse_drag_do_not_hide_reflow() {
    let lines = numbered_lines(100);
    let mut terminal = test_terminal(60, 16);
    let cases = [
        (vec![None, Some("a\nb\nc")], vec!["a\nb", "z"]),
        (vec![Some("a")], vec!["z"]),
    ];
    for (cards, replacements) in cases {
        let mut app = fixture(&lines, &cards);
        let stop = cross_seven_rows(&mut app, &mut terminal, false);
        let height = app.chat.content_height();
        for (index, replacement) in replacements.into_iter().enumerate() {
            update_card(&mut app, index, replacement);
        }
        draw(&mut app, &mut terminal);
        assert_eq!(app.chat.content_height(), height);
        assert_cancelled(&mut app, &mut terminal, stop);
    }
}

#[test]
fn standalone_tail_growth_keeps_the_drawn_prefix() {
    use crate::protocol::WingEvent;

    let lines = numbered_lines(100);
    for append in [false, true] {
        for draw_first in [false, true] {
            let mut terminal = test_terminal(60, 16);
            let mut app = fixture(&lines, &[None]);
            let stop = cross_seven_rows(&mut app, &mut terminal, true);
            let height = app.chat.content_height();
            if append {
                app.handle_event(WingEvent::Text {
                    content: "\n\nmore\n\nend".into(),
                    meta: fixture_meta(),
                });
            }
            if draw_first {
                draw(&mut app, &mut terminal);
                assert_eq!(app.chat.content_height() > height, append);
                assert!(app.chat.is_follow_frozen());
            }
            app.handle_mouse(release(stop));
            assert_copy(&mut app, &lines, 73, 88);
            assert!(app.toast.is_none());
        }
    }
}

#[test]
fn either_budget_limit_prevents_partial_copy_but_allows_shrinking() {
    let lines = numbered_lines(100);
    for (limit_rows, limit_bytes) in [(1, usize::MAX), (usize::MAX, 1)] {
        for shrink in [false, true] {
            let mut app = fixture(&lines, &[]);
            let mut terminal = test_terminal(60, 16);
            scroll_to_first(&mut app, &mut terminal, 73);
            let band = app.chat.geometry().area;
            let edge = (band.right() - 1, band.bottom() - 1);
            app.handle_mouse(press((band.x, band.y)));
            app.chat.set_selection_budget(limit_rows, limit_bytes);
            app.handle_mouse(drag(edge));
            draw(&mut app, &mut terminal);
            for _ in 0..3 {
                assert!(app.tick_selection_autoscroll());
                draw(&mut app, &mut terminal);
            }
            let (retained, bytes) = app.chat.retained_selection_usage();
            assert!(retained <= limit_rows && bytes <= limit_bytes);
            if shrink {
                app.chat.scroll_up(3);
                draw(&mut app, &mut terminal);
                let stop = (edge.0, band.y + 3);
                app.handle_mouse(drag(stop));
                app.handle_mouse(release(stop));
                assert_copy(&mut app, &lines, 73, 76);
            } else {
                app.handle_mouse(release(edge));
                assert_cancelled(&mut app, &mut terminal, edge);
            }
        }
    }
}

#[test]
fn pending_rows_copy_only_while_their_layout_stays_stable() {
    use crate::protocol::WingEvent;

    let lines = numbered_lines(100);
    for change in [false, true] {
        let mut app = test_app();
        app.clear_welcome();
        app.chat.push(ChatCell::AssistantMessage("Tail".into()));
        app.chat
            .push_pending("pending-fixture".into(), Submission::text(lines.join("\n")));
        let mut terminal = test_terminal(60, 16);
        let stop = cross_seven_rows(&mut app, &mut terminal, true);
        if change {
            app.handle_event(WingEvent::Text {
                content: "\n\nmore".into(),
                meta: fixture_meta(),
            });
        }
        app.handle_mouse(release(stop));
        if change {
            assert_cancelled(&mut app, &mut terminal, stop);
        } else {
            assert_copy(&mut app, &lines, 73, 88);
        }
    }
}

#[test]
fn header_height_and_image_layout_changes_abort_cross_screen_selection() {
    use crate::render::markdown::{CellPixels, ImageOpts};

    let lines = numbered_lines(100);
    for change_header in [false, true] {
        let mut app = fixture(&lines, &[]);
        let mut terminal = test_terminal(60, 16);
        let stop = cross_seven_rows(&mut app, &mut terminal, true);
        if change_header {
            app.chat.set_header(vec!["new banner".into()]);
        } else {
            let area = app.chat.geometry().area;
            let images = ImageOpts::anchor(None, Vec::new(), CellPixels::new(12, 24));
            let (first, last) = app
                .selection
                .bounds()
                .map(|(first, last)| (first.row, last.row))
                .unwrap();
            let ctx = crate::render::renderable::CellContext {
                palette: &app.palette,
                thinking_mode: app.config.rendering.thinking,
                thinking_expanded: app.chat.thinking_expansion(),
                layout: &app.config.layout,
                images: &images,
            };
            assert!(
                app.chat
                    .check_selection_frame(area, &ctx, first, last, false)
                    .is_none()
            );
            app.cancel_selection();
            assert_finished(&app);
            continue;
        }
        draw(&mut app, &mut terminal);
        assert_cancelled(&mut app, &mut terminal, stop);
    }
}

#[test]
fn snapshots_transfer_one_row_per_step_and_discard_rows_on_reversal() {
    let lines = numbered_lines(900);
    let mut app = fixture(&lines, &[]);
    let mut terminal = test_terminal(60, 16);
    scroll_to_first(&mut app, &mut terminal, 73);
    let band = app.chat.geometry().area;
    let edge = (band.right() - 1, band.bottom() - 1);
    app.handle_mouse(press((band.x, band.y)));
    app.handle_mouse(drag(edge));
    draw(&mut app, &mut terminal);
    for count in 1..=512 {
        assert!(app.tick_selection_autoscroll());
        draw(&mut app, &mut terminal);
        let usage = app.chat.retained_selection_usage();
        assert_eq!(usage.0, count);
        if count == 256 || count == 512 {
            draw(&mut app, &mut terminal);
            assert_eq!(app.chat.retained_selection_usage(), usage);
        }
    }
    app.chat.scroll_up(515);
    draw(&mut app, &mut terminal);
    assert_eq!(app.chat.retained_selection_usage(), (0, 0));
    let before_anchor = (band.x, band.y);
    app.handle_mouse(drag(before_anchor));
    draw(&mut app, &mut terminal);
    app.handle_mouse(release(before_anchor));
    assert_copy(&mut app, &lines, 70, 72);
}

#[test]
fn skipping_a_whole_viewport_reports_missing_rows() {
    let lines = numbered_lines(100);
    let mut app = fixture(&lines, &[]);
    let mut terminal = test_terminal(60, 16);
    scroll_to_first(&mut app, &mut terminal, 33);
    let band = app.chat.geometry().area;
    let edge = (band.right() - 1, band.bottom() - 1);
    app.handle_mouse(press((band.x, band.y)));
    app.handle_mouse(drag(edge));
    draw(&mut app, &mut terminal);
    for _ in 0..band.height + 1 {
        assert!(app.tick_selection_autoscroll());
    }
    draw(&mut app, &mut terminal);
    app.handle_mouse(release(edge));
    assert_cancelled(&mut app, &mut terminal, edge);
}

#[test]
fn copies_wide_graphemes_indentation_and_interior_blank_rows_across_frames() {
    let mut lines = numbered_lines(100);
    lines[74] = "    界 A\u{0301}".to_owned();
    lines[75].clear();
    lines[76] = "  👩‍💻 tail".to_owned();
    let mut app = fixture(&lines, &[]);
    let mut terminal = test_terminal(60, 16);
    let stop = cross_seven_rows(&mut app, &mut terminal, true);
    app.handle_mouse(release(stop));
    assert_copy(&mut app, &lines, 73, 88);
}

#[test]
fn keeps_selecting_across_the_committed_and_pending_boundaries() {
    let lines = numbered_lines(100);
    let mut app = test_app();
    app.clear_welcome();
    app.chat
        .push(ChatCell::UserMessage(lines[..60].join("\n").into()));
    app.chat
        .push_pending("first".into(), Submission::text(lines[60..70].join("\n")));
    app.chat
        .push_pending("second".into(), Submission::text(lines[70..].join("\n")));
    let mut terminal = test_terminal(60, 16);
    draw(&mut app, &mut terminal);
    app.chat.scroll_up(app.chat.scroll_position() - 49);
    draw(&mut app, &mut terminal);
    assert_eq!(numbered_rows(&app, &terminal)[0].0, 48);
    let band = app.chat.geometry().area;
    let edge = (band.right() - 1, band.bottom() - 1);
    app.handle_mouse(press((band.x, band.y)));
    app.handle_mouse(drag(edge));
    draw(&mut app, &mut terminal);
    for _ in 0..25 {
        assert!(app.tick_selection_autoscroll());
        draw(&mut app, &mut terminal);
        assert!(app.selection.is_press_active());
    }
    let endpoint = numbered_rows(&app, &terminal)
        .into_iter()
        .find(|&(_, y)| y == edge.1)
        .unwrap()
        .0;
    app.handle_mouse(release(edge));
    match app.drain_intents().as_slice() {
        [AppIntent::CopyToClipboard(text)] => {
            let expected = [
                lines[48..60].join("\n"),
                lines[60..70].join("\n"),
                lines[70..=endpoint].join("\n"),
            ]
            .join("\n\n\n");
            assert_eq!(text, &expected);
        }
        other => panic!("expected one complete copy, got {other:?}"),
    }
    assert!(app.toast.is_none());
    assert_finished(&app);
}

#[test]
fn retains_already_drawn_pending_rows_when_a_wheel_step_passes_the_focus() {
    let lines = numbered_lines(100);
    let mut app = test_app();
    app.clear_welcome();
    app.chat
        .push_pending("queued".into(), Submission::text(lines.join("\n")));
    let mut terminal = test_terminal(60, 16);
    scroll_to_first(&mut app, &mut terminal, 73);
    let band = app.chat.geometry().area;
    app.handle_mouse(press((band.x, band.y)));
    app.handle_mouse(drag((band.right() - 1, band.y + 1)));
    draw(&mut app, &mut terminal);
    app.handle_mouse(crossterm::event::MouseEvent {
        column: band.x + 3,
        row: band.y + 3,
        ..wheel_down()
    });
    draw(&mut app, &mut terminal);
    assert_eq!(numbered_rows(&app, &terminal)[0].0, 76);
    let stop = (band.right() - 1, band.y + 4);
    app.handle_mouse(drag(stop));
    app.handle_mouse(release(stop));
    assert_copy(&mut app, &lines, 73, 80);
}

#[test]
fn a_streaming_cell_shrinking_into_queued_rows_cancels_before_copy() {
    use crate::protocol::WingEvent;

    let mut app = test_app();
    app.clear_welcome();
    app.handle_event(WingEvent::Text {
        content: format!("[file](./{}", "fixture/".repeat(35)),
        meta: fixture_meta(),
    });
    app.chat.push_pending(
        "pending".into(),
        Submission::text("queued text must not be copied"),
    );
    let mut terminal = test_terminal(60, 24);
    draw(&mut app, &mut terminal);
    let band = app.chat.geometry().area;
    let start = (band.x + 2, band.y + 3);
    let stop = (band.x + 23, start.1);
    let before = app.chat.content_height();
    app.handle_mouse(press(start));
    app.handle_mouse(drag(stop));
    draw(&mut app, &mut terminal);
    assert!(app.selection.is_press_active());
    app.handle_event(WingEvent::Text {
        content: ")".into(),
        meta: fixture_meta(),
    });
    draw(&mut app, &mut terminal);
    assert!(app.chat.content_height() + 2 < before);
    assert_cancelled(&mut app, &mut terminal, stop);
}

#[test]
fn a_press_after_a_same_screen_stream_delta_still_copies_the_drawn_text() {
    use crate::protocol::WingEvent;

    let mut app = test_app();
    app.clear_welcome();
    app.handle_event(WingEvent::Text {
        content: "stable prefix\n\nTail".into(),
        meta: fixture_meta(),
    });
    let mut terminal = test_terminal(60, 16);
    draw(&mut app, &mut terminal);
    let band = app.chat.geometry().area;
    app.handle_event(WingEvent::Text {
        content: " some text".into(),
        meta: fixture_meta(),
    });
    let stop = (band.right() - 1, band.y);
    app.handle_mouse(press((band.x, band.y)));
    app.handle_mouse(drag(stop));
    draw(&mut app, &mut terminal);
    app.handle_mouse(release(stop));
    match app.drain_intents().as_slice() {
        [AppIntent::CopyToClipboard(text)] => assert!(text.contains("stable prefix")),
        other => panic!("expected one copy, got {other:?}"),
    }
    assert!(app.toast.is_none());
    assert_finished(&app);
}

#[test]
fn a_narrow_terminal_draws_the_incomplete_copy_notice_once() {
    let lines = numbered_lines(100);
    let mut app = fixture(&lines, &[]);
    let mut terminal = test_terminal(19, 16);
    scroll_to_first(&mut app, &mut terminal, 40);
    let band = app.chat.geometry().area;
    let stop = (band.right() - 1, band.bottom() - 1);
    app.handle_mouse(press((band.x, band.y)));
    app.chat.set_selection_budget(1, usize::MAX);
    app.handle_mouse(drag(stop));
    draw(&mut app, &mut terminal);
    for _ in 0..3 {
        assert!(app.tick_selection_autoscroll());
        draw(&mut app, &mut terminal);
    }
    app.handle_mouse(release(stop));
    let expires = app.toast.as_ref().expect("copy failure toast").deadline();
    draw(&mut app, &mut terminal);
    let buffer = terminal.backend().buffer();
    assert!((0..buffer.area.height).any(|y| {
        (0..buffer.area.width)
            .map(|x| buffer[(x, y)].symbol())
            .collect::<String>()
            .contains("Not copied")
    }));
    app.handle_mouse(release(stop));
    assert_eq!(app.toast.as_ref().unwrap().deadline(), expires);
    assert!(app.drain_intents().is_empty());
    assert_finished(&app);
}

#[test]
fn a_stream_update_inside_the_archived_cell_cannot_mix_frames() {
    use crate::protocol::WingEvent;

    let lines = numbered_lines(100);
    for redraw in [false, true] {
        let mut app = test_app();
        app.clear_welcome();
        app.handle_event(WingEvent::Text {
            content: lines.join("\n\n"),
            meta: fixture_meta(),
        });
        let mut terminal = test_terminal(60, 16);
        draw(&mut app, &mut terminal);
        app.chat.scroll_up(40);
        draw(&mut app, &mut terminal);
        let band = app.chat.geometry().area;
        let edge = (band.right() - 1, band.bottom() - 1);
        app.handle_mouse(press((band.x, band.y)));
        app.handle_mouse(drag(edge));
        draw(&mut app, &mut terminal);
        assert!(app.tick_selection_autoscroll());
        draw(&mut app, &mut terminal);
        assert_eq!(app.chat.retained_selection_usage().0, 1);
        app.handle_event(WingEvent::Text {
            content: " active tail".into(),
            meta: fixture_meta(),
        });
        if redraw {
            draw(&mut app, &mut terminal);
        }
        app.handle_mouse(release(edge));
        assert_cancelled(&mut app, &mut terminal, edge);
    }
}

fn start_bash_timer(app: &mut App) {
    use crate::protocol::{ToolExecutionTiming, WingEvent};

    app.handle_event(WingEvent::ToolExecutionTiming {
        tool_call_id: "card-0".into(),
        timing: ToolExecutionTiming {
            elapsed_ms: 0,
            running: true,
            timeout_secs: None,
        },
        meta: fixture_meta(),
    });
    app.chat.tick_bash_timers_for_frame();
}

fn advance_bash_timer(app: &mut App, elapsed: std::time::Duration) {
    app.chat.cells[0].mutate(|cell| {
        let ChatCell::ToolCall(block) = cell else {
            panic!("expected the Bash fixture")
        };
        block.started_at = Some(std::time::Instant::now() - elapsed);
    });
    let generation = app.chat.cells[0].generation();
    app.chat.tick_bash_timers_for_frame();
    assert_eq!(app.chat.cells[0].generation(), generation + 1);
}

#[test]
fn equal_height_bash_timer_ticks_preserve_cross_screen_copy() {
    let lines = numbered_lines(100);
    for redraw in [false, true] {
        let mut app = fixture(&lines, &[None]);
        start_bash_timer(&mut app);
        let mut terminal = test_terminal(60, 16);
        let stop = cross_seven_rows(&mut app, &mut terminal, true);
        let height = app.chat.content_height();
        advance_bash_timer(&mut app, std::time::Duration::from_secs(2));
        if redraw {
            draw(&mut app, &mut terminal);
            assert_eq!(app.chat.content_height(), height);
            assert_eq!(numbered_rows(&app, &terminal)[0].0, 80);
        }
        app.handle_mouse(release(stop));
        assert_copy(&mut app, &lines, 73, 88);
        assert!(app.toast.is_none());
    }
}

#[test]
fn a_timer_wrapping_to_another_row_still_invalidates_the_selection() {
    let lines = numbered_lines(100);
    let elapsed = std::time::Duration::from_secs(100_000);
    let width = (18..40)
        .find(|&width| {
            let mut app = fixture(&lines, &[None]);
            start_bash_timer(&mut app);
            let mut terminal = test_terminal(width, 16);
            draw(&mut app, &mut terminal);
            let old_height = app.chat.content_height();
            advance_bash_timer(&mut app, elapsed);
            draw(&mut app, &mut terminal);
            app.chat.content_height() > old_height
        })
        .expect("Bash timer should wrap at a narrow width");
    for redraw in [false, true] {
        let mut app = fixture(&lines, &[None]);
        start_bash_timer(&mut app);
        let mut terminal = test_terminal(width, 16);
        let stop = cross_seven_rows(&mut app, &mut terminal, true);
        advance_bash_timer(&mut app, elapsed);
        if redraw {
            draw(&mut app, &mut terminal);
        }
        app.handle_mouse(release(stop));
        assert_cancelled(&mut app, &mut terminal, stop);
    }
}

#[test]
fn a_timer_tick_before_press_does_not_swallow_a_link_click() {
    let mut app = fixture(&["fixture".into()], &[None]);
    app.chat.push(ChatCell::AssistantMessage(
        "[docs](https://example.test)".into(),
    ));
    start_bash_timer(&mut app);
    let mut terminal = test_terminal(60, 16);
    draw(&mut app, &mut terminal);
    let (y, links) = app.chat.frame_links().first().expect("link is visible");
    let point = (links[0].start, *y);
    advance_bash_timer(&mut app, std::time::Duration::from_secs(2));
    app.handle_mouse(press(point));
    app.handle_mouse(release(point));
    match app.drain_intents().as_slice() {
        [AppIntent::OpenLink(url)] => assert_eq!(url, "https://example.test"),
        other => panic!("expected one link open, got {other:?}"),
    }
    assert!(app.toast.is_none());
    assert_finished(&app);
}
