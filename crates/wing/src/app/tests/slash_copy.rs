//! Exercise `/copy` from key and text submission through the visible frame and intents.

use crossterm::event::KeyCode;

use super::support::{draw, frame_text, key, test_app, test_terminal};
use crate::app::{App, AppIntent};
use crate::ui::chat_view::ChatCell;
use crate::ui::input_area::SubmitPayload;
use crate::ui::popup::ActivePopup;
use crate::ui::toast::ToastKind;

const FIRST_REPLY: &str = "ALPHA\nsecond line";
const LAST_REPLY: &str = "BRAVO";

fn app_with_replies() -> App {
    let mut app = test_app();
    app.clear_welcome();
    app.chat
        .push(ChatCell::AssistantMessage(FIRST_REPLY.into()));
    app.chat
        .push(ChatCell::SystemMessage("between replies".into()));
    app.chat.push(ChatCell::AssistantMessage(LAST_REPLY.into()));
    app.refresh_copy_candidates();
    assert_eq!(
        app.popup.cache.copies,
        [("1".into(), "ALPHA".into()), ("2".into(), "BRAVO".into())]
    );
    app.drain_intents();
    app
}

fn type_command(app: &mut App, command: &str) {
    for character in command.chars() {
        app.handle_key(key(KeyCode::Char(character)));
    }
}

fn assert_copy(app: &mut App, command: &str, expected: Option<&str>) {
    let intents = app.drain_intents();
    assert!(
        !intents
            .iter()
            .any(|intent| matches!(intent, AppIntent::SendMessage { .. })),
        "{command:?} must stay local"
    );
    assert!(
        app.chat.pending.is_empty(),
        "{command:?} created a pending bubble"
    );
    let copied: Vec<_> = intents
        .iter()
        .filter_map(|intent| match intent {
            AppIntent::CopyToClipboard(content) => Some(content.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(copied.as_slice(), expected.as_slice(), "{command:?}");
}

fn assert_warning(app: &App, command: &str, message: &str) {
    let toast = app
        .toast
        .as_ref()
        .unwrap_or_else(|| panic!("no warning for {command:?}"));
    assert_eq!(toast.kind, ToastKind::Warning, "{command:?}");
    assert!(
        toast.message.contains(message),
        "{command:?}: {}",
        toast.message
    );
}

#[test]
fn invalid_number_with_empty_candidates_warns_in_the_next_frame() {
    for args in ["1x", "-1", "1 2", "１", "18446744073709551616"] {
        let command = format!("/copy {args}");
        let mut app = app_with_replies();
        let mut terminal = test_terminal(120, 38);
        draw(&mut app, &mut terminal);
        type_command(&mut app, &command);
        assert!(
            matches!(&app.popup.active, ActivePopup::SubCommand { command, rows, .. }
                if command == "/copy" && rows.is_empty()),
            "expected an empty copy popup for {command:?}"
        );
        app.handle_key(key(KeyCode::Enter));
        draw(&mut app, &mut terminal);
        assert_copy(&mut app, &command, None);
        assert_warning(&app, &command, "Invalid number");
        let frame = frame_text(terminal.backend().buffer());
        assert!(
            frame.contains("Invalid number") && frame.contains("/copy [N]"),
            "{command:?}:\n{frame}"
        );
        assert!(!frame.contains("Copied!"), "{command:?}:\n{frame}");
        assert!(app.input.text().is_empty(), "{command:?}");
    }
}

#[test]
fn invalid_text_submission_without_a_popup_stays_local() {
    let mut app = app_with_replies();
    let command = "/copy 1x";
    assert!(!app.popup.active.is_active());
    assert!(app.submit_message(SubmitPayload::text(command)));
    assert_copy(&mut app, command, None);
    assert_warning(&app, command, "/copy [N]");
}

#[test]
fn correcting_an_invalid_number_copies_only_the_requested_reply() {
    let mut app = app_with_replies();
    type_command(&mut app, "/copy 1x");
    app.handle_key(key(KeyCode::Enter));
    assert_copy(&mut app, "/copy 1x", None);
    type_command(&mut app, "/copy 1");
    app.handle_key(key(KeyCode::Enter));
    assert_copy(&mut app, "/copy 1", Some(FIRST_REPLY));
}

#[test]
fn numbered_commands_copy_the_full_reply() {
    for (command, expected) in [
        ("/copy 2", LAST_REPLY),
        ("/copy +1", FIRST_REPLY),
        ("/copy 01", FIRST_REPLY),
        ("/copy   1", FIRST_REPLY),
    ] {
        let mut app = app_with_replies();
        type_command(&mut app, command);
        app.handle_key(key(KeyCode::Enter));
        assert_copy(&mut app, command, Some(expected));
        assert!(app.toast.is_none(), "{command:?}");
    }
}

#[test]
fn omitted_number_defaults_to_the_last_reply_and_honors_popup_selection() {
    for command in ["/copy", "/copy   "] {
        let mut app = app_with_replies();
        assert!(app.submit_message(SubmitPayload::text(command)));
        assert_copy(&mut app, command, Some(LAST_REPLY));
    }
    for (move_up, expected) in [(false, LAST_REPLY), (true, FIRST_REPLY)] {
        let mut app = app_with_replies();
        type_command(&mut app, "/copy ");
        assert!(app.popup.active.has_items());
        if move_up {
            app.handle_key(key(KeyCode::Up));
        }
        app.handle_key(key(KeyCode::Enter));
        assert_copy(&mut app, "/copy popup selection", Some(expected));
    }
}

#[test]
fn missing_reply_keeps_the_existing_warning() {
    for command in ["/copy 0", "/copy 3"] {
        let mut app = app_with_replies();
        type_command(&mut app, command);
        app.handle_key(key(KeyCode::Enter));
        assert_copy(&mut app, command, None);
        assert_warning(&app, command, "No assistant message to copy");
    }
    let mut app = test_app();
    app.clear_welcome();
    app.drain_intents();
    type_command(&mut app, "/copy");
    app.handle_key(key(KeyCode::Enter));
    assert_copy(&mut app, "/copy", None);
    assert_warning(&app, "/copy", "No assistant message to copy");
}
