//! Mouse interaction tests — press / drag / release, links, composer.
//!
//! Moved out of `app/mod.rs` when the lanes moved out of the composition
//! root: the assertions are unchanged, only their file changed.

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

use super::support::*;
use crate::app::*;
use crate::ui::chat_view::ChatCell;
use crate::ui::input_area::cursor_screen_pos;
use crate::ui::toast::ToastKind;

#[test]
fn test_drag_select_copies_the_selected_text() {
    let mut app = app_with_message();
    let mut terminal = test_terminal(40, 12);
    draw(&mut app, &mut terminal);

    let band = app.chat.geometry().area;
    assert!(band.height > 1 && app.chat.is_at_bottom());

    assert_eq!(
        app.handle_mouse(press((band.x + 2, band.y + 1))),
        MouseOutcome::Immediate,
        "a press inside the chat band starts a selection"
    );
    // The run loop always draws a frame after handling the press; the drag
    // snap reads the row graphemes that frame snapshotted.
    draw(&mut app, &mut terminal);
    assert_eq!(
        app.handle_mouse(drag((band.x + 12, band.y + 1))),
        MouseOutcome::Coalesced,
        "a drag changes the highlight, coalesced by the frame gate"
    );
    draw(&mut app, &mut terminal);

    // The drag frame carries the highlight over exactly the selected span.
    assert_eq!(
        reversed_cells(&terminal),
        (band.x + 2..band.x + 13)
            .map(|x| (x, band.y + 1))
            .collect::<Vec<_>>()
    );

    assert_eq!(
        app.handle_mouse(release((band.x + 13, band.y + 1))),
        MouseOutcome::Immediate
    );
    match app.drain_intents().as_slice() {
        [AppIntent::CopyToClipboard(text)] => assert_eq!(text, "hello world"),
        other => panic!("expected exactly one clipboard intent, got {other:?}"),
    }

    // Release clears the highlight immediately — no residue, no Esc.
    draw(&mut app, &mut terminal);
    assert!(
        reversed_cells(&terminal).is_empty(),
        "the selection must leave no highlight behind"
    );
    draw(&mut app, &mut terminal);
    assert!(reversed_cells(&terminal).is_empty());
}

#[test]
fn test_click_without_drag_copies_nothing() {
    let mut app = app_with_message();
    let mut terminal = test_terminal(40, 12);
    draw(&mut app, &mut terminal);
    let band = app.chat.geometry().area;

    assert_eq!(
        app.handle_mouse(press((band.x + 2, band.y + 1))),
        MouseOutcome::Immediate
    );
    assert_eq!(
        app.handle_mouse(release((band.x + 2, band.y + 1))),
        MouseOutcome::Immediate
    );
    assert!(app.drain_intents().is_empty(), "a click selects nothing");
    assert!(
        app.chat.is_at_bottom(),
        "a click at the bottom must not leave the view unfollowed"
    );

    draw(&mut app, &mut terminal);
    assert!(reversed_cells(&terminal).is_empty());
}

/// App whose chat holds one assistant message with a markdown link, so the
/// link's screen row / column can be read back from the frame map.
fn app_with_link() -> App {
    let mut app = test_app();
    app.clear_welcome();
    app.chat.push(ChatCell::AssistantMessage(
        "see [docs](https://example.com) now".into(),
    ));
    app
}

/// App whose chat is taller than the band, with a link in the middle — so
/// scrolling really moves the content under the pointer.
fn app_with_scrollable_link() -> App {
    let mut app = test_app();
    app.clear_welcome();
    for i in 0..4 {
        app.chat
            .push(ChatCell::UserMessage(format!("above {i}").into()));
    }
    app.chat.push(ChatCell::AssistantMessage(
        "[docs](https://example.com)".into(),
    ));
    for i in 0..2 {
        app.chat
            .push(ChatCell::UserMessage(format!("below {i}").into()));
    }
    app
}

/// Targets of the `OpenLink` intents drained so far (ignores clipboard
/// intents: pressing, scrolling the view and releasing is a *selection*
/// sweep — pre-existing behaviour — but it must never open a link).
fn open_intents(app: &mut App) -> Vec<String> {
    app.drain_intents()
        .into_iter()
        .filter_map(|intent| match intent {
            AppIntent::OpenLink(target) => Some(target),
            _ => None,
        })
        .collect()
}

/// The link's hit box in the drawn frame.
fn link_box(app: &App) -> ((u16, u16), (u16, u16)) {
    let (row, links) = app
        .chat
        .frame_links()
        .first()
        .expect("frame has a link")
        .clone();
    let link = &links[0];
    ((link.start, row), (link.end - 1, row))
}

#[test]
fn test_click_on_a_link_opens_it_without_copying() {
    let mut app = app_with_link();
    let mut terminal = test_terminal(60, 12);
    draw(&mut app, &mut terminal);
    let (start, _end) = link_box(&app);

    assert_eq!(app.handle_mouse(press(start)), MouseOutcome::Immediate);
    assert_eq!(app.handle_mouse(release(start)), MouseOutcome::Immediate);
    match app.drain_intents().as_slice() {
        [AppIntent::OpenLink(target)] => assert_eq!(target, "https://example.com"),
        other => panic!("expected exactly one open intent, got {other:?}"),
    }
    assert!(
        app.chat.is_at_bottom(),
        "a click must not leave the view unfollowed"
    );
    draw(&mut app, &mut terminal);
    assert!(
        reversed_cells(&terminal).is_empty(),
        "no highlight for a click"
    );
}

#[test]
fn test_drag_across_a_link_selects_instead_of_opening() {
    let mut app = app_with_link();
    let mut terminal = test_terminal(60, 12);
    draw(&mut app, &mut terminal);
    let (start, (end, row)) = link_box(&app);

    assert_eq!(app.handle_mouse(press(start)), MouseOutcome::Immediate);
    draw(&mut app, &mut terminal);
    assert_eq!(
        app.handle_mouse(drag((end, row))),
        MouseOutcome::Coalesced,
        "a drag stays coalesced, even on a link"
    );
    draw(&mut app, &mut terminal);
    assert_eq!(
        app.handle_mouse(release((end, row))),
        MouseOutcome::Immediate
    );

    match app.drain_intents().as_slice() {
        [AppIntent::CopyToClipboard(text)] => {
            assert!(
                text.contains("docs"),
                "expected the link text, got {text:?}"
            );
        }
        other => panic!("expected exactly one clipboard intent, got {other:?}"),
    }
}

#[test]
fn test_click_outside_a_link_does_nothing() {
    let mut app = app_with_link();
    let mut terminal = test_terminal(60, 12);
    draw(&mut app, &mut terminal);
    let band = app.chat.geometry().area;
    let ((start, row), _) = link_box(&app);

    // The bullet prefix sits left of the link, plain text right of it.
    for at in [(band.x, row), (band.x + 1, row), (start - 1, row)] {
        assert_eq!(
            app.handle_mouse(press(at)),
            MouseOutcome::Immediate,
            "{at:?}"
        );
        assert_eq!(app.handle_mouse(release(at)), MouseOutcome::Immediate);
        assert!(
            app.drain_intents().is_empty(),
            "a click at {at:?} must not do anything"
        );
    }
}

#[test]
fn test_cancelled_gesture_never_opens_the_link() {
    // Focus loss aborts the gesture; the release that follows must be a
    // no-op even though it lands on the link.
    let mut app = app_with_link();
    let mut terminal = test_terminal(60, 12);
    draw(&mut app, &mut terminal);
    let (start, _) = link_box(&app);

    assert_eq!(app.handle_mouse(press(start)), MouseOutcome::Immediate);
    app.cancel_selection();
    assert_eq!(app.handle_mouse(release(start)), MouseOutcome::Ignored);
    assert!(app.drain_intents().is_empty());

    // ...and a structural change (width) does the same through the draw.
    assert_eq!(app.handle_mouse(press(start)), MouseOutcome::Immediate);
    let mut resized = test_terminal(30, 12);
    draw(&mut app, &mut resized);
    assert_eq!(
        app.handle_mouse(release(start)),
        MouseOutcome::Ignored,
        "the width change aborted the gesture"
    );
    assert!(
        app.drain_intents().is_empty(),
        "aborted selection opens nothing"
    );
}

#[test]
fn test_link_click_uses_the_press_frame_snapshot() {
    // The target is the one recorded at press time: the frame in between
    // shows a *different* link under the same pointer, and the click still
    // opens what the user pressed on.
    let mut app = app_with_link();
    let mut terminal = test_terminal(60, 12);
    draw(&mut app, &mut terminal);
    let (at, _) = link_box(&app);

    assert_eq!(app.handle_mouse(press(at)), MouseOutcome::Immediate);
    app.chat.cells[0].mutate(|cell| {
        *cell = ChatCell::AssistantMessage("see [docs](https://changed.example) now".into());
    });
    draw(&mut app, &mut terminal);
    assert_eq!(app.handle_mouse(release(at)), MouseOutcome::Immediate);
    match app.drain_intents().as_slice() {
        [AppIntent::OpenLink(target)] => assert_eq!(target, "https://example.com"),
        other => panic!("expected the pressed link, got {other:?}"),
    }
}

#[test]
fn test_release_off_the_anchor_is_not_a_click() {
    // Both halves of "never moved": no drag event *and* the pointer back on
    // the anchor. A release elsewhere (here: the same column after the view
    // scrolled, and a plain different column) opens nothing.
    let mut app = app_with_scrollable_link();
    let mut terminal = test_terminal(60, 12);
    draw(&mut app, &mut terminal);
    let (at, _) = link_box(&app);

    assert_eq!(app.handle_mouse(press(at)), MouseOutcome::Immediate);
    app.chat.scroll_up(2);
    draw(&mut app, &mut terminal);
    assert_eq!(app.handle_mouse(release(at)), MouseOutcome::Immediate);
    assert!(
        open_intents(&mut app).is_empty(),
        "the content under the pointer changed: not a click"
    );

    // Back at the bottom (the link is in place again): a release on a
    // different column is rejected by the anchor check.
    app.chat.scroll_down(2, app.geometry.chat_height());
    draw(&mut app, &mut terminal);
    let ((start, row), _) = link_box(&app);
    assert_eq!(
        app.handle_mouse(press((start, row))),
        MouseOutcome::Immediate
    );
    assert_eq!(
        app.handle_mouse(release((start + 6, row))),
        MouseOutcome::Immediate
    );
    assert!(open_intents(&mut app).is_empty());

    // The unchanged press/release pair is still a click (control).
    draw(&mut app, &mut terminal);
    let ((start, row), _) = link_box(&app);
    assert_eq!(
        app.handle_mouse(press((start, row))),
        MouseOutcome::Immediate
    );
    assert_eq!(
        app.handle_mouse(release((start, row))),
        MouseOutcome::Immediate
    );
    assert_eq!(
        open_intents(&mut app),
        vec!["https://example.com".to_string()]
    );
}

#[test]
fn test_wheel_over_a_link_still_scrolls() {
    let mut app = app_with_link();
    let mut terminal = test_terminal(60, 12);
    draw(&mut app, &mut terminal);
    let ((start, row), _) = link_box(&app);
    let before = app.chat.scroll_position();

    app.chat.scroll_up(5);
    let scrolled = app.chat.scroll_position();
    assert_eq!(scrolled, before, "content fits: nothing to scroll");
    assert_eq!(
        app.handle_mouse(mouse_at(
            crossterm::event::MouseEventKind::ScrollUp,
            (start, row)
        )),
        MouseOutcome::Immediate
    );
    assert!(
        app.drain_intents().is_empty(),
        "the wheel never opens a link"
    );
}

#[test]
fn test_press_outside_the_interactive_regions_never_starts_a_selection() {
    let mut app = app_with_message();
    let mut terminal = test_terminal(40, 12);
    draw(&mut app, &mut terminal);
    let band = app.chat.geometry().area;

    // The status bar belongs to neither region: the press is ignored, no
    // selection starts, and the following drag / release stay inert.
    let status = (band.x + 2, 0);
    assert!(!app.chat.contains_screen(status.0, status.1));
    assert!(!app.composer_contains(status.0, status.1));
    assert_eq!(
        app.handle_mouse(press(status)),
        MouseOutcome::Ignored,
        "press at {status:?} is ignored"
    );
    assert!(!app.selection.is_press_active());
    assert_eq!(
        app.handle_mouse(drag((band.x + 5, band.y + 1))),
        MouseOutcome::Ignored
    );
    assert_eq!(
        app.handle_mouse(release((band.x + 5, band.y + 1))),
        MouseOutcome::Ignored
    );
    assert!(app.drain_intents().is_empty());
}

#[test]
fn test_press_in_the_composer_starts_a_composer_selection() {
    let mut app = app_with_message();
    let mut terminal = test_terminal(40, 12);
    draw(&mut app, &mut terminal);
    let composer = app.input.rendered_area();
    let (_tx, ty, _rows) = composer_text(&app);
    let at = (composer.x + 4, ty);
    assert!(app.composer_contains(at.0, at.1));
    assert!(
        !app.chat.contains_screen(at.0, at.1),
        "the composer sits below the chat band"
    );

    assert_eq!(app.handle_mouse(press(at)), MouseOutcome::Immediate);
    assert_eq!(
        app.selection.region(),
        Some(SelectionRegion::Composer),
        "the press decides the region"
    );
    assert!(
        app.chat.is_at_bottom(),
        "a composer press must not freeze the chat's follow state"
    );
    assert!(
        app.selection.deadline().is_none(),
        "the composer has no edge auto-scroll"
    );
}

// ── Composer pointer: drag select, click to place the cursor ──────

#[test]
fn test_composer_drag_selects_and_copies_the_draft() {
    let mut app = app_with_draft("hello world");
    let mut terminal = test_terminal(40, 12);
    draw(&mut app, &mut terminal);
    let (tx, ty, _rows) = composer_text(&app);
    assert_eq!(app.input.line_count(), 1);

    assert_eq!(
        app.handle_mouse(press((tx, ty))),
        MouseOutcome::Immediate,
        "a press inside the composer starts a selection"
    );
    assert_eq!(
        app.handle_mouse(drag((tx + 4, ty))),
        MouseOutcome::Coalesced,
        "a drag is a flood: coalesced by the frame gate"
    );
    draw(&mut app, &mut terminal);

    // The drag frame highlights "hello" — five cells right after the
    // prefix, and nothing outside the composer (the `> ` prompt included).
    let reversed = reversed_cells(&terminal);
    assert_eq!(reversed, (0..5).map(|dx| (tx + dx, ty)).collect::<Vec<_>>());

    assert_eq!(
        app.handle_mouse(release((tx + 4, ty))),
        MouseOutcome::Immediate
    );
    match app.drain_intents().as_slice() {
        [AppIntent::CopyToClipboard(text)] => assert_eq!(text, "hello"),
        other => panic!("expected exactly one clipboard intent, got {other:?}"),
    }
    draw(&mut app, &mut terminal);
    assert!(
        reversed_cells(&terminal).is_empty(),
        "the release must leave no highlight behind"
    );
    assert!(
        app.chat.is_at_bottom(),
        "the composer selection never freezes the chat's follow state"
    );
}

#[test]
fn test_composer_drag_across_a_soft_wrap_copies_one_line() {
    // Width 26 → a text area of 18 columns (the float takes 2, the card's
    // frame 6): 24 characters fold into two visual rows (18 + 6).
    let mut app = app_with_draft("abcdefghijklmnopqrstuvwx");
    let mut terminal = test_terminal(26, 12);
    draw(&mut app, &mut terminal);
    let (tx, ty, rows) = composer_text(&app);
    assert_eq!(rows, 2, "the draft wraps into two visual rows");

    let from = (tx + 2, ty);
    let to = (tx + 3, ty + 1);
    app.handle_mouse(press(from));
    app.handle_mouse(drag(to));
    draw(&mut app, &mut terminal);

    // The highlight covers the first row from column 2 and the second row
    // up to column 4.
    let reversed = reversed_cells(&terminal);
    assert_eq!(
        reversed,
        (2..18)
            .map(|col| (tx + col, ty))
            .chain((0..4).map(|col| (tx + col, ty + 1)))
            .collect::<Vec<_>>()
    );

    app.handle_mouse(release(to));
    match app.drain_intents().as_slice() {
        [AppIntent::CopyToClipboard(text)] => assert_eq!(
            text, "cdefghijklmnopqrstuv",
            "a soft wrap is a display fold, not a newline in the draft"
        ),
        other => panic!("expected exactly one clipboard intent, got {other:?}"),
    }
}

#[test]
fn test_composer_drag_beyond_the_region_clamps_to_the_visible_window() {
    // Width 26 → a text area of 18 columns (the float takes 2, the card's
    // frame 6): 24 characters fold into two visual rows (18 + 6).
    let mut app = app_with_draft("abcdefghijklmnopqrstuvwx");
    let mut terminal = test_terminal(26, 12);
    draw(&mut app, &mut terminal);
    let (tx, ty, rows) = composer_text(&app);
    assert_eq!(rows, 2);

    // Press on the second row, drag up into the chat band: the pointer
    // stays mapped into the press's region and clamps to its first visible
    // row, so the selection grows to the top of the window.
    app.handle_mouse(press((tx + 3, ty + 1)));
    assert!(app.mouse_drag(tx + 1, ty - 8));
    assert_eq!(app.selection.region(), Some(SelectionRegion::Composer));
    app.handle_mouse(release((tx + 1, ty - 8)));
    match app.drain_intents().as_slice() {
        [AppIntent::CopyToClipboard(text)] => assert_eq!(text, "cdefghijklmnopqrstu"),
        other => panic!("expected the clamped draft fragment, got {other:?}"),
    }
}

/// A gesture that started in the draft keeps meaning the draft when the
/// pointer overshoots onto the card's own frame: the border is not text, but
/// it is not a hole either — releasing on it must still finish the selection
/// (a drag that never leaves the card is the common case, and the card is
/// only three rows tall for a one-line draft).
#[test]
fn test_composer_release_on_the_card_frame_still_copies() {
    let mut app = app_with_draft("hello world");
    let mut terminal = test_terminal(40, 12);
    draw(&mut app, &mut terminal);
    let composer = app.input.rendered_area();
    let (tx, ty, _rows) = composer_text(&app);

    for (label, row) in [
        ("the meta rail", composer.bottom() - 1),
        ("the top rail", composer.y),
        ("above the card", composer.y - 1),
        ("below the card", composer.bottom()),
    ] {
        app.selection = Default::default();
        app.handle_mouse(press((tx, ty)));
        app.handle_mouse(drag((tx + 4, row)));
        app.handle_mouse(release((tx + 4, row)));
        match app.drain_intents().as_slice() {
            [AppIntent::CopyToClipboard(text)] => {
                assert_eq!(text, "hello", "{label}: the selection survived")
            }
            other => panic!("{label}: expected the draft fragment, got {other:?}"),
        }
    }
}

#[test]
fn test_composer_click_places_the_cursor() {
    let mut app = app_with_draft("hello world");
    let mut terminal = test_terminal(40, 12);
    draw(&mut app, &mut terminal);
    let composer = app.input.rendered_area();
    let (tx, ty, _rows) = composer_text(&app);
    // `set_text` leaves the cursor at the end, so the click is a visible move.
    assert_eq!((app.input.cursor_row, app.input.cursor_col), (0, 11));

    let at = (tx + 6, ty);
    assert_eq!(app.handle_mouse(press(at)), MouseOutcome::Immediate);
    assert_eq!(
        app.handle_mouse(release(at)),
        MouseOutcome::Immediate,
        "a press + release without motion is a click"
    );
    assert_eq!(
        (app.input.cursor_row, app.input.cursor_col),
        (0, 6),
        "the click places the cursor before the character under it"
    );
    assert!(!app.selection.is_press_active());
    assert!(
        app.drain_intents().is_empty(),
        "a click selects nothing and copies nothing"
    );
    // The rendered cursor sits exactly where the pointer was.
    let (cursor_x, cursor_y) = cursor_screen_pos(&app.input, &composer);
    assert_eq!((cursor_x, cursor_y), at, "the cursor follows the click");
    draw(&mut app, &mut terminal);
    assert!(reversed_cells(&terminal).is_empty());
}

#[test]
fn test_composer_click_on_a_wide_character_places_the_cursor_before_it() {
    let mut app = app_with_draft("你好世界");
    let mut terminal = test_terminal(40, 12);
    draw(&mut app, &mut terminal);
    let composer = app.input.rendered_area();
    let (tx, ty, _rows) = composer_text(&app);
    // "世" occupies the fifth and sixth cell of the text area; either cell
    // resolves to the position before it (a char index has no half-cell
    // precision).
    for column in [4usize, 5] {
        let at = (tx + column as u16, ty);
        app.handle_mouse(press(at));
        app.handle_mouse(release(at));
        assert_eq!(
            (app.input.cursor_row, app.input.cursor_col),
            (0, 2),
            "click on cell {column} of 世"
        );
        // A char index has no half-cell precision: the right half of a wide
        // character resolves to its left edge, which is the documented ±1.
        let (cursor_x, _) = cursor_screen_pos(&app.input, &composer);
        let delta = (cursor_x as i32 - at.0 as i32).abs();
        assert!(delta <= 1, "cursor x {cursor_x} vs. click column {}", at.0);
    }
    assert!(app.drain_intents().is_empty());
}

#[test]
fn test_composer_click_on_a_scrolled_window_places_the_cursor() {
    // Width 20 → text width 18, max input lines 10 but only 3 fit in the
    // test layout: the window follows the cursor.
    let mut app = test_app();
    app.clear_welcome();
    let draft = (0..8)
        .map(|i| format!("line-{i}"))
        .collect::<Vec<_>>()
        .join("\n");
    app.input.set_text(&draft);
    let mut terminal = test_terminal(20, 12);
    draw(&mut app, &mut terminal);
    let (tx, ty, rows) = composer_text(&app);
    assert!(
        app.input.vertical_scroll > 0,
        "the window scrolled to keep the cursor visible"
    );

    let window_row = rows - 1;
    let at = (tx + 2, ty + window_row);
    app.handle_mouse(press(at));
    app.handle_mouse(release(at));

    let expected_line = app.input.vertical_scroll + window_row as usize;
    assert_eq!(app.input.cursor_row, expected_line);
    assert_eq!(app.input.cursor_col, 2);
}

#[test]
fn test_composer_empty_draft_drag_copies_nothing() {
    // Only the placeholder is on screen: it is not draft content, so a drag
    // over it selects nothing and copies nothing.
    let mut app = app_with_draft("");
    let mut terminal = test_terminal(40, 12);
    draw(&mut app, &mut terminal);
    let (tx, ty, _rows) = composer_text(&app);

    app.handle_mouse(press((tx, ty)));
    app.handle_mouse(drag((tx + 6, ty)));
    draw(&mut app, &mut terminal);
    assert!(
        reversed_cells(&terminal).is_empty(),
        "the placeholder must not be highlighted"
    );
    app.handle_mouse(release((tx + 6, ty)));
    assert!(
        app.drain_intents().is_empty(),
        "the placeholder must not be copied"
    );
}

/// A chip is one unit to the pointer too: a click anywhere on its cells puts
/// the cursor *before* it (like a wide character), and a click past it lands
/// after the whole label.
#[test]
fn test_composer_click_on_a_chip_resolves_to_its_edge() {
    let mut app = app_with_draft("see ");
    app.input.insert_str("1\n2\n3\n4");
    let chip_len = "[Pasted text #1 +3 lines]".chars().count() as u16;
    let mut terminal = test_terminal(60, 12);
    draw(&mut app, &mut terminal);
    let (tx, ty, _) = composer_text(&app);
    assert_eq!(
        app.input.cursor_col,
        4 + chip_len as usize,
        "after the chip"
    );

    // On the label's last cell still means "before the whole chip".
    let at = (tx + 4 + chip_len - 1, ty);
    app.handle_mouse(press(at));
    app.handle_mouse(release(at));
    assert_eq!(
        (app.input.cursor_row, app.input.cursor_col),
        (0, 4),
        "the chip is not entered from the pointer either"
    );

    // Past its trailing edge: the insertion point after the chip.
    let at = (tx + 4 + chip_len + 1, ty);
    app.handle_mouse(press(at));
    app.handle_mouse(release(at));
    assert_eq!(
        (app.input.cursor_row, app.input.cursor_col),
        (0, 4 + chip_len as usize)
    );
}

/// Dragging across a chip copies the label the screen shows — whole: a drag
/// that starts inside the label still includes all of it, and one that ends
/// on it stops at its trailing edge.
#[test]
fn test_composer_drag_over_a_chip_copies_the_whole_label() {
    let chip = "[Pasted text #1 +3 lines]";
    let chip_len = chip.chars().count() as u16;

    // From the text before the chip to a cell inside the label.
    let mut app = app_with_draft("see ");
    app.input.insert_str("1\n2\n3\n4");
    let mut terminal = test_terminal(60, 12);
    draw(&mut app, &mut terminal);
    let (tx, ty, _) = composer_text(&app);
    app.handle_mouse(press((tx, ty)));
    app.handle_mouse(drag((tx + 4 + 8, ty)));
    draw(&mut app, &mut terminal);
    app.handle_mouse(release((tx + 4 + 8, ty)));
    match app.drain_intents().as_slice() {
        [AppIntent::CopyToClipboard(text)] => {
            assert_eq!(text, &format!("see {chip}"), "the label comes whole");
        }
        other => panic!("expected the draft fragment, got {other:?}"),
    }

    // From inside the label to its trailing edge: exactly the label.
    let mut app = app_with_draft("see ");
    app.input.insert_str("1\n2\n3\n4");
    let mut terminal = test_terminal(60, 12);
    draw(&mut app, &mut terminal);
    let (tx, ty, _) = composer_text(&app);
    app.handle_mouse(press((tx + 4 + 10, ty)));
    app.handle_mouse(drag((tx + 4 + chip_len, ty)));
    draw(&mut app, &mut terminal);
    app.handle_mouse(release((tx + 4 + chip_len, ty)));
    match app.drain_intents().as_slice() {
        [AppIntent::CopyToClipboard(text)] => assert_eq!(text, chip),
        other => panic!("expected exactly the chip label, got {other:?}"),
    }
}

/// 在途图片 chip 的标签动画（进度 / spinner，每 ~100ms 一次）**不是**用户的内容变更：
/// composer 的拖选必须跟着标签平移，而不是被判为「草稿变了」被中止。
#[test]
fn test_composer_drag_survives_an_in_flight_chip_label_update() {
    use crate::tui::ClipboardEvent;

    let mut app = app_with_draft("aa ");
    // 走 App 的接线（协议机的「读开始」）——占位符与在途句柄一起建立。
    app.handle_clipboard(ClipboardEvent::ImageReadStarted {
        mime: "image/png".into(),
    });
    app.input.insert_str(" zz");
    let mut terminal = test_terminal(40, 12);
    draw(&mut app, &mut terminal);
    let (tx, ty, _) = composer_text(&app);
    assert_eq!(app.input.text(), "aa [Image #1 ⠋] zz");

    // 拖选 "zz"：`aa ` 占 3 格，标签 12 格，空格 1 格 → 两个 z 在 16 / 17。
    let first_z = tx + 3 + 12 + 1;
    assert_eq!(
        app.handle_mouse(press((first_z, ty))),
        MouseOutcome::Immediate
    );
    assert_eq!(
        app.handle_mouse(drag((first_z + 1, ty))),
        MouseOutcome::Coalesced
    );

    // 传输中的进度：同一个 chip 的标签变长，选区跟着平移。
    app.handle_clipboard(ClipboardEvent::ReadProgress {
        received: 256 * 1024,
    });
    assert_eq!(app.input.text(), "aa [Image #1 ⠋ ↓256KB] zz");
    assert_eq!(
        app.selection.region(),
        Some(SelectionRegion::Composer),
        "标签动画不许中止拖选"
    );

    // 高亮落在平移后的那两个字符上（指针跟着文本走）。
    draw(&mut app, &mut terminal);
    // 标签长了多少，选区就该挪多少（两个 z 永远在同一个逻辑位置）。
    let grew = "aa [Image #1 ⠋ ↓256KB] zz".chars().count() - "aa [Image #1 ⠋] zz".chars().count();
    let shifted_z = first_z + grew as u16;
    assert_eq!(
        reversed_cells(&terminal),
        vec![(shifted_z, ty), (shifted_z + 1, ty)],
        "高亮跟着标签平移"
    );

    app.handle_mouse(release((shifted_z + 1, ty)));
    match app.drain_intents().as_slice() {
        [AppIntent::CopyToClipboard(text)] => assert_eq!(text, "zz"),
        other => panic!("expected the draft fragment, got {other:?}"),
    }
}

/// 反向对照：占位符**落定**是真正的内容变化（标签换成图片信息），拖选照旧中止 ——
/// 守卫只放行"标签在动、内容没动"的那一类改写。
#[test]
fn test_composer_selection_aborts_when_a_chip_settles() {
    use crate::tui::ClipboardEvent;
    use crate::util::image_compress::CompressedImage;

    let mut app = app_with_draft("aa ");
    app.handle_clipboard(ClipboardEvent::ImageReadStarted {
        mime: "image/png".into(),
    });
    app.input.insert_str(" zz");
    let mut terminal = test_terminal(40, 12);
    draw(&mut app, &mut terminal);
    let (tx, ty, _) = composer_text(&app);

    let first_z = tx + "aa [Image #1 ⠋] ".chars().count() as u16;
    app.handle_mouse(press((first_z, ty)));
    app.handle_mouse(drag((first_z + 1, ty)));
    assert_eq!(app.selection.region(), Some(SelectionRegion::Composer));

    // 图片压缩完成 → 占位符落定（标签换成正式文案）：内容变了。
    let target = *app.image_reads.front().expect("在途句柄");
    app.on_clipboard_compressed(
        target,
        Ok(CompressedImage {
            bytes: vec![0xFF; 2048],
            width: 4,
            height: 2,
        }),
    );
    draw(&mut app, &mut terminal);
    assert_eq!(
        app.selection.region(),
        None,
        "落定改变了标签的语义，拖选中止（保守侧）"
    );
    assert!(app.input.text().ends_with("[Image #1 4×2 2KB] zz"));
}

/// Delete (forward) deletes a chip whole from its leading edge — the mirror
/// of Backspace from the trailing one.
#[test]
fn test_composer_delete_removes_a_chip_whole() {
    let mut app = app_with_draft("see ");
    app.input.insert_str("1\n2\n3\n4");
    // The cursor sits right after the chip; step before it and delete.
    app.input.cursor_col = "see ".chars().count();
    app.handle_key(key(crossterm::event::KeyCode::Delete));
    assert_eq!(app.input.text(), "see ");
    assert_eq!((app.input.cursor_row, app.input.cursor_col), (0, 4));
    assert_eq!(
        app.input.chips.paste_payload(1),
        None,
        "the payload goes with the chip"
    );
}

/// Backspace deletes a chip whole — the keyboard's side of the same rule.
#[test]
fn test_composer_backspace_removes_a_chip_whole() {
    let mut app = app_with_draft("see ");
    app.input.insert_str("1\n2\n3\n4");
    app.handle_key(key(crossterm::event::KeyCode::Backspace));
    assert_eq!(app.input.text(), "see ");
    assert_eq!((app.input.cursor_row, app.input.cursor_col), (0, 4));
    assert_eq!(
        app.input.chips.paste_payload(1),
        None,
        "the payload goes with the chip"
    );
}

/// A compressed picture of `bytes` bytes, 4 × 2.
fn picture(bytes: usize) -> crate::util::image_compress::CompressedImage {
    crate::util::image_compress::CompressedImage {
        bytes: vec![0; bytes],
        width: 4,
        height: 2,
    }
}

/// Submitting a draft with pictures: the intent keeps the text and the pictures
/// apart (06's `SendMessage` shape), the pictures in appearance order — and the
/// label never leaks into the text.
#[test]
fn test_composer_submit_carries_the_pictures_apart_from_the_text() {
    let mut app = app_with_draft("看看这个");
    app.input.insert_image(picture(1024));
    app.input.insert_image(picture(2048));

    app.handle_key(key(crossterm::event::KeyCode::Enter));

    match app.drain_intents().as_slice() {
        [
            AppIntent::SendMessage {
                content, images, ..
            },
        ] => {
            assert_eq!(content, "看看这个", "标签不进文本");
            assert_eq!(images.len(), 2);
            assert_eq!(images[0].bytes.len(), 1024, "顺序 = 出现序");
            assert_eq!(images[1].bytes.len(), 2048);
            assert_eq!((images[0].width, images[0].height), (4, 2));
        }
        other => panic!("expected exactly one SendMessage, got {other:?}"),
    }
    assert_eq!(app.input.text(), "", "提交后草稿（含 chip）清空");
    assert!(app.input.chips.paste_payload(1).is_none());
}

/// A picture-only draft submits too: a chip is content, and the message carries
/// the picture with an empty text.
#[test]
fn test_composer_submits_a_picture_only_draft() {
    let mut app = app_with_draft("");
    app.input.insert_image(picture(16));

    app.handle_key(key(crossterm::event::KeyCode::Enter));

    match app.drain_intents().as_slice() {
        [
            AppIntent::SendMessage {
                content, images, ..
            },
        ] => {
            assert_eq!(content, "");
            assert_eq!(images.len(), 1);
            assert_eq!(images[0].bytes.len(), 16);
        }
        other => panic!("expected a picture-only SendMessage, got {other:?}"),
    }
}

/// The plain-text path is byte-for-byte what it was: no pictures, no `media`.
#[test]
fn test_composer_submit_without_pictures_keeps_an_empty_image_list() {
    let mut app = app_with_draft("hello");
    app.handle_key(key(crossterm::event::KeyCode::Enter));
    match app.drain_intents().as_slice() {
        [
            AppIntent::SendMessage {
                content, images, ..
            },
        ] => {
            assert_eq!(content, "hello");
            assert!(images.is_empty());
        }
        other => panic!("expected one SendMessage, got {other:?}"),
    }
}

/// Submitting text that **is** a frontend command drops the pictures the draft
/// carried: the command runs locally, it is not a message, so there is nowhere
/// for a picture to ride (a paste chip's payload survives that path — its text
/// form is already inside the submitted text — a picture's does not).
///
/// The drop is announced: it is rare, but a silently vanished picture is the
/// worst outcome.
#[test]
fn test_submitting_a_command_drops_the_pictures_with_a_notice() {
    let mut app = app_with_draft("/clear");
    app.input.insert_image(picture(1024));
    // What the screen shows (the chip) and what the command sees (the text)
    // are two different things — the label is dropped from the expanded text.
    assert_eq!(app.input.text(), "/clear[Image #1 4×2 1KB]");
    app.chat
        .push(ChatCell::AssistantMessage("about to be cleared".into()));

    app.handle_key(key(crossterm::event::KeyCode::Enter));

    let intents = app.drain_intents();
    assert!(
        !intents
            .iter()
            .any(|i| matches!(i, AppIntent::SendMessage { .. })),
        "a picture never rides a command: {intents:?}"
    );
    assert!(app.chat.is_empty(), "the command itself ran");
    let toast = app.toast.as_ref().expect("图片丢了要看得见");
    assert_eq!(toast.kind, ToastKind::Info);
    assert!(
        toast.message.contains("dropped") && toast.message.contains("/clear"),
        "提示要说清是哪条命令：{toast:?}"
    );
    assert_eq!(app.input.text(), "", "提交后草稿（含 chip）清空");
}

/// A **must-select** command is the other rewrite point: Enter restores the
/// draft as plain text and re-arms the popup instead of sending anything, so
/// the pictures the draft carried go with the rewrite.
///
/// The drop is announced here too — same notice as the command path, not a
/// different one: the picture is gone either way, and the user is about to
/// re-paste to send it.
#[test]
fn test_a_must_select_command_rewrite_drops_the_pictures_too() {
    let mut app = app_with_draft("/fork");
    app.input.insert_image(picture(1024));
    assert_eq!(app.input.text(), "/fork[Image #1 4×2 1KB]");

    app.handle_key(key(crossterm::event::KeyCode::Enter));

    let intents = app.drain_intents();
    assert!(
        !intents
            .iter()
            .any(|i| matches!(i, AppIntent::SendMessage { .. })),
        "must-select 命令不会被当消息发出去: {intents:?}"
    );
    assert_eq!(app.input.text(), "/fork", "草稿回到纯文本");
    assert!(
        app.popup.active.is_active(),
        "must-select 命令的 popup 重新打开（回车留在草稿里等候选）"
    );
    assert!(
        app.input.submit_payload().images.is_empty(),
        "注册表里也没有留下载荷（不会变成看不见的附件）"
    );
    let toast = app.toast.as_ref().expect("图片丢了要看得见");
    assert_eq!(toast.kind, ToastKind::Info);
    assert!(
        toast.message.contains("dropped") && toast.message.contains("/fork"),
        "提示要说清是哪条命令：{toast:?}"
    );
}

fn app_with_command_popup(draft: &str, completion: Option<&str>, submits: bool) -> App {
    let mut app = app_with_draft(draft);
    app.popup.cache.branches = vec![("uuid-1".into(), "preview".into())];
    app.update_popup_from_input();
    let popup = &app.popup.active;
    assert!(popup.is_active(), "{draft:?}");
    assert_eq!(popup.has_items(), completion.is_some(), "{draft:?}");
    assert_eq!(popup.completion_text().as_deref(), completion, "{draft:?}");
    assert_eq!(popup.should_submit(), submits, "{draft:?}");
    assert_eq!(
        popup.is_must_select_empty(),
        completion.is_none(),
        "{draft:?}"
    );
    app.drain_intents();
    app
}

fn assert_command_popup_newline(
    draft: &str,
    completion: Option<&str>,
    submits: bool,
    modifiers: KeyModifiers,
) -> App {
    let mut app = app_with_command_popup(draft, completion, submits);
    let mut terminal = test_terminal(100, 30);
    draw(&mut app, &mut terminal);
    app.drain_intents();

    app.handle_key(KeyEvent::new(KeyCode::Enter, modifiers));
    let intents = app.drain_intents();
    assert_eq!(
        app.input.text(),
        format!("{draft}\n"),
        "{modifiers:?}, intents: {intents:?}, toast: {:?}",
        app.toast.as_ref().map(|toast| &toast.message),
    );
    assert_eq!((app.input.cursor_row, app.input.cursor_col), (1, 0));
    assert!(intents.is_empty(), "{intents:?}");
    assert!(app.toast.is_none());
    assert!(app.aside_card().is_none());

    draw(&mut app, &mut terminal);
    let (x, y, rows) = composer_text(&app);
    assert!(rows >= 2);
    assert_eq!(
        terminal.get_cursor_position().expect("terminal cursor"),
        ratatui::layout::Position::new(x, y + 1),
    );
    assert!(app.drain_intents().is_empty());

    app.handle_key(KeyEvent::new(KeyCode::Char('Z'), KeyModifiers::SHIFT));
    assert_eq!(app.input.text(), format!("{draft}\nZ"));
    assert!(app.drain_intents().is_empty());
    draw(&mut app, &mut terminal);
    let (x, y, rows) = composer_text(&app);
    assert!(rows >= 2);
    let frame = terminal.backend().buffer();
    let first_line: String = (x..x + draft.len() as u16)
        .map(|column| frame[(column, y)].symbol())
        .collect();
    assert_eq!(first_line, draft, "{}", frame_text(frame));
    assert_eq!(frame[(x, y + 1)].symbol(), "Z", "{}", frame_text(frame));
    assert!(app.toast.is_none());
    assert!(app.aside_card().is_none());
    app.drain_intents();
    app
}

mod command_popup_newlines {
    use super::*;

    macro_rules! check_newlines {
        ($draft:literal, $completion:expr, $submits:literal) => {
            #[test]
            fn shift_enter() {
                assert_command_popup_newline($draft, $completion, $submits, KeyModifiers::SHIFT);
            }

            #[test]
            fn alt_enter() {
                assert_command_popup_newline($draft, $completion, $submits, KeyModifiers::ALT);
            }
        };
    }

    mod aside {
        use super::*;

        check_newlines!("/bt why", Some("/btw"), true);
    }

    mod rewind_candidate {
        use super::*;

        check_newlines!("/rewind ", Some("/rewind uuid-1"), true);
    }

    mod no_matching_candidate {
        use super::*;

        check_newlines!("/rewind zz", None, false);
    }

    mod command_needing_selection {
        use super::*;

        check_newlines!("/fo", Some("/fork "), false);
    }

    #[test]
    fn plain_enter_confirms_the_popup_selection() {
        let mut aside = app_with_command_popup("/bt why", Some("/btw"), true);
        aside.handle_key(key(KeyCode::Enter));
        assert!(matches!(
            aside.drain_intents().as_slice(),
            [AppIntent::AskAside { question, .. }] if question == "why"
        ));
        assert!(aside.aside_card().is_some());
        assert_eq!(aside.input.text(), "");

        let mut rewind = app_with_command_popup("/rewind ", Some("/rewind uuid-1"), true);
        rewind.handle_key(key(KeyCode::Enter));
        assert!(matches!(
            rewind.drain_intents().as_slice(),
            [AppIntent::RewindSession { target_uuid }] if target_uuid == "uuid-1"
        ));
        assert_eq!(rewind.input.text(), "");

        let mut no_match = app_with_command_popup("/rewind zz", None, false);
        no_match.handle_key(key(KeyCode::Enter));
        assert!(no_match.drain_intents().is_empty());
        assert_eq!(no_match.input.text(), "/rewind zz");
        let toast = no_match.toast.as_ref().expect("empty selection warning");
        assert_eq!(toast.kind, ToastKind::Warning);
        assert!(toast.message.starts_with("No matching candidates"));

        let mut fork = app_with_command_popup("/fo", Some("/fork "), false);
        fork.handle_key(key(KeyCode::Enter));
        assert!(fork.drain_intents().is_empty());
        assert_eq!(fork.input.text(), "/fork ");
        assert_eq!(
            fork.popup.active.completion_text().as_deref(),
            Some("/fork uuid-1")
        );
    }

    #[test]
    fn combined_modifiers_split_at_the_cursor_and_keep_the_paste() {
        let mut app = app_with_command_popup("/bt ", Some("/btw"), true);
        let paste = "one\ntwo\nthree";
        app.handle_paste(paste);
        assert_eq!(app.input.chips.paste_payload(1), Some(paste));
        let before = app.input.text();
        let chip = before
            .strip_prefix("/bt ")
            .expect("paste chip after command");
        app.handle_key(key(KeyCode::Left));
        assert_eq!(app.input.cursor_col, 4);
        assert_eq!(app.popup.active.completion_text().as_deref(), Some("/btw"));

        app.handle_key(KeyEvent::new(
            KeyCode::Enter,
            KeyModifiers::SHIFT | KeyModifiers::ALT,
        ));
        assert_eq!(app.input.text(), format!("/bt \n{chip}"));
        assert_eq!(app.input.expand_and_get_text(), format!("/bt \n{paste}"));
        assert_eq!(app.input.chips.paste_payload(1), Some(paste));
        assert_eq!((app.input.cursor_row, app.input.cursor_col), (1, 0));
        assert!(app.drain_intents().is_empty());
        assert!(app.toast.is_none());
        assert!(app.aside_card().is_none());
    }

    #[test]
    fn modified_enter_at_the_line_limit_leaves_the_draft_alone() {
        use crate::ui::input_area::helpers::MAX_INPUT_LINES;

        let draft = format!("/bt why{}", "\nmore".repeat(MAX_INPUT_LINES - 1));
        let mut app = app_with_command_popup(&draft, Some("/btw"), true);
        let cursor = (app.input.cursor_row, app.input.cursor_col);
        assert_eq!(app.input.lines().len(), MAX_INPUT_LINES);

        for modifiers in [KeyModifiers::SHIFT, KeyModifiers::ALT] {
            app.handle_key(KeyEvent::new(KeyCode::Enter, modifiers));
            assert_eq!(app.input.text(), draft);
            assert_eq!((app.input.cursor_row, app.input.cursor_col), cursor);
            assert!(app.drain_intents().is_empty());
            assert!(app.toast.is_none());
            assert!(app.aside_card().is_none());
        }
    }

    #[test]
    fn ctrl_j_matches_newline_editing_with_and_without_a_popup() {
        let mut popup = app_with_command_popup("/rewind zz", None, false);
        let mut closed = app_with_draft("/rewind zz");
        closed.popup.cache.branches = popup.popup.cache.branches.clone();
        assert!(!closed.popup.active.is_active());
        let mut no_command = app_with_draft("hello");
        let ctrl_j = KeyEvent::new(KeyCode::Char('j'), KeyModifiers::CONTROL);
        popup.handle_key(ctrl_j);
        closed.handle_key(ctrl_j);
        no_command.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::ALT));

        assert_eq!(popup.input.text(), "/rewind zz\n");
        assert_eq!(popup.input.text(), closed.input.text());
        assert_eq!(no_command.input.text(), "hello\n");
        for app in [&mut popup, &mut closed, &mut no_command] {
            assert_eq!((app.input.cursor_row, app.input.cursor_col), (1, 0));
            assert!(app.drain_intents().is_empty());
            assert!(app.toast.is_none());
        }
    }

    #[test]
    fn unfilled_candidate_cache_only_refreshes() {
        let mut app = app_with_draft("/rewind ");
        app.update_popup_from_input();
        assert_eq!(
            app.popup.active.completion_text().as_deref(),
            Some("/rewind ")
        );
        assert!(matches!(
            app.drain_intents().as_slice(),
            [AppIntent::FetchBranches]
        ));

        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::ALT));
        assert_eq!(app.input.text(), "/rewind \n");
        assert!(matches!(
            app.drain_intents().as_slice(),
            [AppIntent::FetchBranches]
        ));
        assert!(app.toast.is_none());
    }

    #[test]
    fn tab_arrows_and_escape_keep_their_popup_actions() {
        let mut app = app_with_command_popup("/rewind ", Some("/rewind uuid-1"), true);
        app.popup
            .cache
            .branches
            .push(("uuid-2".into(), "other".into()));
        app.update_popup_from_input();
        assert_eq!(app.popup.active.selected_name(), Some("uuid-1"));
        app.handle_key(key(KeyCode::Down));
        assert_eq!(app.popup.active.selected_name(), Some("uuid-2"));
        app.handle_key(key(KeyCode::Up));
        assert_eq!(app.popup.active.selected_name(), Some("uuid-1"));
        assert_eq!(app.input.text(), "/rewind ");

        app.handle_key(key(KeyCode::Tab));
        assert_eq!(app.input.text(), "/rewind uuid-1");
        assert!(app.popup.active.is_active());
        app.handle_key(key(KeyCode::Esc));
        assert!(!app.popup.active.is_active());
        assert_eq!(app.input.text(), "/rewind uuid-1");
        assert!(app.drain_intents().is_empty());
    }

    #[test]
    fn higher_priority_panels_keep_modified_enter() {
        use crate::app::modal::KeyRoute;
        use crate::shared::panels::picker::ModelPanel;
        use crate::shared::panels::settings::{SettingsPanel, View};
        use wing_api_client::models::{SettingsGetResponse, SettingsSchemaResponse};

        let mut app = app_with_command_popup("/bt why", Some("/btw"), true);
        app.register_ask_panel(single_choice_panel("ask", &["yes", "no"]));
        app.settings_panel = Some(SettingsPanel::new(
            &SettingsSchemaResponse {
                version: "fixture".into(),
                root: crate::config::catalog::interface_catalog(),
                config_path: "fixture.yaml".into(),
                groups: vec![],
            },
            SettingsGetResponse {
                values: serde_json::json!({}),
                secrets: Default::default(),
                fingerprint: "fixture".into(),
                problems: vec![],
                setup_mode: false,
                config_path: "fixture.yaml".into(),
            },
            None,
            View::Tree,
        ));
        app.drain_intents();

        let enter = [KeyModifiers::SHIFT, KeyModifiers::ALT]
            .map(|modifiers| KeyEvent::new(KeyCode::Enter, modifiers));
        assert!(app.popup.active.is_active());
        for event in enter {
            assert_eq!(app.route_key(&event), KeyRoute::Settings);
            app.handle_key(event);
            assert_eq!(app.input.text(), "/bt why");
            assert!(app.drain_intents().is_empty());
        }

        app.settings_panel = None;
        assert!(app.popup.active.is_active());
        for event in enter {
            assert_eq!(app.route_key(&event), KeyRoute::AskPanel);
        }
        app.handle_key(enter[0]);
        assert!(app.ask_panels.front().expect("ask panel").on_confirm_page());
        assert_eq!(app.input.text(), "/bt why");
        app.clear_ask_state();

        // A delayed model fetch can present the picker after the user has reopened a command popup.
        app.present_model_panel(ModelPanel::new(vec![model_group("p", &["m1"])], None));
        assert!(app.popup.active.is_active());
        for event in enter {
            assert_eq!(app.route_key(&event), KeyRoute::ModelPicker);
        }
        app.handle_key(enter[1]);
        assert_eq!(app.input.text(), "/bt why");
        assert!(matches!(
            app.drain_intents().as_slice(),
            [AppIntent::UpdateSession(update)] if update.model_id.as_deref() == Some("m1")
        ));
    }

    #[test]
    fn plain_enter_confirms_a_rewind_candidate_after_a_newline() {
        let mut app = app_with_command_popup("/rewind ", Some("/rewind uuid-1"), true);
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::ALT));
        assert_eq!(app.input.text(), "/rewind \n");
        assert!(app.drain_intents().is_empty());
        assert_eq!(app.popup.active.selected_name(), Some("uuid-1"));

        app.handle_key(key(KeyCode::Enter));
        assert!(matches!(
            app.drain_intents().as_slice(),
            [AppIntent::RewindSession { target_uuid }] if target_uuid == "uuid-1"
        ));
        assert_eq!(app.input.text(), "");
        assert!(app.toast.is_none());
    }

    #[test]
    fn plain_enter_rejects_a_rewind_argument_split_by_a_newline() {
        let mut app = app_with_command_popup("/rewind uuid", Some("/rewind uuid-1"), true);
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::SHIFT));
        for c in ['-', '1'] {
            app.handle_key(key(KeyCode::Char(c)));
        }
        let draft = "/rewind uuid\n-1";
        assert_eq!(app.input.text(), draft);
        assert!(app.popup.active.is_must_select_empty());
        assert!(app.drain_intents().is_empty());
        assert!(app.toast.is_none());

        app.handle_key(key(KeyCode::Enter));
        assert_eq!(app.input.text(), draft);
        assert!(app.drain_intents().is_empty());
        let toast = app.toast.as_ref().expect("empty selection warning");
        assert_eq!(toast.kind, ToastKind::Warning);
        assert!(toast.message.starts_with("No matching candidates"));
    }

    #[test]
    fn plain_enter_submits_the_completed_multiline_question() {
        let mut app =
            assert_command_popup_newline("/bt why", Some("/btw"), true, KeyModifiers::SHIFT);
        app.handle_key(key(KeyCode::Enter));
        assert!(matches!(
            app.drain_intents().as_slice(),
            [AppIntent::AskAside { question, .. }] if question == "why\nZ"
        ));
        assert!(app.aside_card().is_some());
        assert_eq!(app.input.text(), "");
    }
}

#[test]
fn test_composer_drag_over_line_breaks_copies_nothing() {
    // Dragging from the end of the first line to the start of the empty
    // second one covers nothing but the line break: no bare `\n` may be
    // copied and no `Copied!` may be claimed.
    let mut app = app_with_draft("ab\n");
    let mut terminal = test_terminal(40, 12);
    draw(&mut app, &mut terminal);
    let (tx, ty, rows) = composer_text(&app);
    assert_eq!(rows, 2, "the empty second line is a row of its own");

    let from = (tx + 2, ty);
    let to = (tx, ty + 1);
    app.handle_mouse(press(from));
    app.handle_mouse(drag(to));
    draw(&mut app, &mut terminal);
    assert!(
        reversed_cells(&terminal).is_empty(),
        "a line-break-only span has no cells to highlight"
    );
    app.handle_mouse(release(to));
    assert!(
        app.drain_intents().is_empty(),
        "a line-break-only selection copies nothing"
    );
}

#[test]
fn test_composer_same_cell_jitter_is_still_a_click() {
    let mut app = app_with_draft("hello world");
    let mut terminal = test_terminal(40, 12);
    draw(&mut app, &mut terminal);
    let (tx, ty, _rows) = composer_text(&app);
    let at = (tx + 6, ty);
    assert_eq!((app.input.cursor_row, app.input.cursor_col), (0, 11));

    // Trackpads report motion inside the same cell: click vs. drag is
    // decided by position, so a jitter must not become a one-character copy.
    app.handle_mouse(press(at));
    assert!(app.mouse_drag(at.0, at.1), "the motion event is tracked");
    assert_eq!(app.handle_mouse(release(at)), MouseOutcome::Immediate);
    assert_eq!(
        (app.input.cursor_row, app.input.cursor_col),
        (0, 6),
        "the jitter is a click: the cursor moves"
    );
    assert!(app.drain_intents().is_empty(), "the jitter copies nothing");

    // Dragging away and back onto the anchor is a zero-width selection too:
    // no copy, and the cursor lands on the release point.
    let mut app = app_with_draft("hello world");
    draw(&mut app, &mut terminal);
    app.handle_mouse(press(at));
    app.handle_mouse(drag((tx + 3, ty)));
    app.handle_mouse(drag(at));
    assert_eq!(app.handle_mouse(release(at)), MouseOutcome::Immediate);
    assert_eq!((app.input.cursor_row, app.input.cursor_col), (0, 6));
    assert!(app.drain_intents().is_empty());
}

#[test]
fn test_wheel_scrolls_the_chat_during_a_composer_selection() {
    let mut app = app_with_draft("hello world");
    let text = (0..30)
        .map(|i| format!("line-{i}"))
        .collect::<Vec<_>>()
        .join("\n");
    app.chat.push(ChatCell::UserMessage(text.into()));
    let mut terminal = test_terminal(40, 12);
    draw(&mut app, &mut terminal);
    let (tx, ty, _rows) = composer_text(&app);

    app.handle_mouse(press((tx, ty)));
    app.handle_mouse(drag((tx + 4, ty)));
    let before = app.chat.scroll_position();
    assert!(before >= WHEEL_SCROLL_LINES, "the view has room to scroll");

    // The wheel is an independent channel: it scrolls the chat and leaves
    // the composer selection (and its anchors) alone.
    assert_eq!(app.handle_mouse(wheel_up()), MouseOutcome::Immediate);
    assert_eq!(app.chat.scroll_position(), before - WHEEL_SCROLL_LINES);
    assert!(app.selection.is_press_active());
    assert_eq!(app.selection.region(), Some(SelectionRegion::Composer));

    app.handle_mouse(release((tx + 4, ty)));
    match app.drain_intents().as_slice() {
        [AppIntent::CopyToClipboard(text)] => assert_eq!(text, "hello"),
        other => panic!("expected the draft fragment, got {other:?}"),
    }
}

#[test]
fn test_composer_edit_aborts_the_selection() {
    /// One abort rule: a label plus the mutation that changes the draft.
    type Case = (&'static str, Box<dyn Fn(&mut App)>);

    let cases: Vec<Case> = vec![
        (
            "typing",
            Box::new(|app: &mut App| {
                app.handle_key(key(crossterm::event::KeyCode::Char('x')));
            }),
        ),
        (
            "paste",
            Box::new(|app: &mut App| {
                app.handle_paste("pasted");
            }),
        ),
        (
            "submit",
            Box::new(|app: &mut App| {
                app.handle_key(key(crossterm::event::KeyCode::Enter));
            }),
        ),
        (
            "backspace",
            Box::new(|app: &mut App| {
                app.handle_key(key(crossterm::event::KeyCode::Backspace));
            }),
        ),
        (
            "draft reset",
            Box::new(|app: &mut App| {
                // Session switch / `/new` restores an empty draft — the
                // highlight must not survive into unrelated text.
                app.input.clear();
            }),
        ),
        (
            "width",
            Box::new(|app: &mut App| {
                // Handled by drawing into a differently sized terminal.
                let _ = app;
            }),
        ),
    ];

    for (label, mutate) in cases {
        let mut app = app_with_draft("hello world");
        let mut terminal = test_terminal(40, 12);
        draw(&mut app, &mut terminal);
        let (tx, ty, _rows) = composer_text(&app);
        app.handle_mouse(press((tx, ty)));
        app.handle_mouse(drag((tx + 4, ty)));
        assert!(app.selection.is_press_active(), "{label}: drag in flight");
        app.drain_intents();

        if label == "width" {
            let mut wider = test_terminal(60, 12);
            draw(&mut app, &mut wider);
            assert!(
                reversed_cells(&wider).is_empty(),
                "{label}: the aborted frame must not paint a highlight"
            );
            draw(&mut app, &mut terminal);
        } else {
            mutate(&mut app);
            draw(&mut app, &mut terminal);
        }

        assert!(
            !app.selection.is_press_active(),
            "{label}: the selection must be aborted"
        );
        assert!(
            reversed_cells(&terminal).is_empty(),
            "{label}: the highlight must be cleared"
        );
        assert_eq!(
            app.handle_mouse(release((tx + 4, ty))),
            MouseOutcome::Ignored,
            "{label}: a release after the abort is a no-op"
        );
        assert!(
            !app.drain_intents()
                .iter()
                .any(|intent| matches!(intent, AppIntent::CopyToClipboard(_))),
            "{label}: nothing may be copied"
        );
    }
}

// ── The status bar's two hot targets (id → copy, pin → toggle) ──

/// The regions the last frame really drew (the click target contract).
fn status_cells(app: &App) -> (ratatui::layout::Rect, ratatui::layout::Rect) {
    let regions = app.geometry.status_regions();
    (
        regions.session_id.expect("the session id region was drawn"),
        regions.pin.expect("the pin face was drawn"),
    )
}

#[test]
fn test_clicking_the_session_id_copies_it() {
    let mut app = app_with_message();
    let mut terminal = test_terminal(120, 12);
    draw(&mut app, &mut terminal);
    let (id, _) = status_cells(&app);

    // 点击本身不改变画面（复制由 intent 完成），所以按下的结果是 Ignored。
    assert_eq!(app.handle_mouse(press((id.x, id.y))), MouseOutcome::Ignored);
    match app.drain_intents().as_slice() {
        [AppIntent::CopyToClipboard(text)] => assert_eq!(text, "test-session"),
        other => panic!("expected exactly one clipboard intent, got {other:?}"),
    }
}

#[test]
fn test_clicking_the_pin_face_toggles_pin_both_ways() {
    let mut app = app_with_message();
    let mut terminal = test_terminal(120, 12);
    draw(&mut app, &mut terminal);
    let (_, pin) = status_cells(&app);

    // 整块都是目标：从左气口到右气口，按哪一列都算"点了星标"。
    for offset in 0..pin.width {
        assert_eq!(
            app.handle_mouse(press((pin.x + offset, pin.y))),
            MouseOutcome::Ignored,
            "column {} of the pin face",
            pin.x + offset
        );
        match app.drain_intents().as_slice() {
            // intent 携带的是**目标状态**：未 pin 的会话点一下 = 请求 pin。
            [AppIntent::SetSessionPin { pinned }] => assert!(*pinned, "not pinned yet"),
            other => panic!("expected a pin intent at +{offset}, got {other:?}"),
        }
    }

    // 服务端回读把它们置为已 pin（`FetchPayload::Info` 的同一路径）——这里
    // 直接翻状态，再点一下必须请求 unpin。
    app.status.pinned = true;
    draw(&mut app, &mut terminal);
    let (_, pin) = status_cells(&app);
    assert_eq!(
        app.handle_mouse(press((pin.x + 1, pin.y))),
        MouseOutcome::Ignored
    );
    match app.drain_intents().as_slice() {
        [AppIntent::SetSessionPin { pinned }] => assert!(!*pinned, "already pinned"),
        other => panic!("expected an unpin intent, got {other:?}"),
    }
}

#[test]
fn test_the_rest_of_the_status_bar_claims_no_pointer() {
    let mut app = app_with_message();
    let mut terminal = test_terminal(120, 12);
    draw(&mut app, &mut terminal);
    let (id, pin) = status_cells(&app);

    // 品牌 / 模型格：点了什么都不发生（不收事件、不发 intent）。
    for column in [0u16, id.x.saturating_sub(1)] {
        assert_eq!(
            app.handle_mouse(press((column, 0))),
            MouseOutcome::Ignored,
            "cell ({column},0) must be inert"
        );
    }
    assert!(
        app.drain_intents().is_empty(),
        "no intent may come out of an inert cell"
    );
    // pin 那块之后（分隔符 / 模型区）同样不认领。
    assert_eq!(
        app.handle_mouse(press((pin.x + pin.width, 0))),
        MouseOutcome::Ignored
    );
    assert!(app.drain_intents().is_empty());
}

#[test]
fn test_a_status_bar_click_never_starts_a_selection() {
    // 状态栏不是可选区（选区只有 chat 与 composer 两个区域）：点它不会
    // 起拖拽选择，也不会因为拖到别处而进入选中态。
    let mut app = app_with_message();
    let mut terminal = test_terminal(120, 12);
    draw(&mut app, &mut terminal);
    let (id, _) = status_cells(&app);

    app.handle_mouse(press((id.x, id.y)));
    assert!(!app.selection.is_press_active());
    app.handle_mouse(drag((id.x + 3, id.y)));
    assert!(!app.selection.is_press_active());
    app.drain_intents(); // 丢掉按下时的那条复制 intent
    app.handle_mouse(release((id.x + 3, id.y)));
    assert!(
        app.drain_intents().is_empty(),
        "the release must not copy anything"
    );
}
