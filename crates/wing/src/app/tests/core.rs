//! Composition-root tests — frame gate and session-scoped caches.
//!
//! Moved out of `app/mod.rs` when the lanes moved out of the composition
//! root: the assertions are unchanged, only their file changed.

use super::support::*;
use crate::app::*;
use crate::shared::session_list::SessionCandidate;

#[test]
fn test_draw_gate_frame_interval() {
    use std::time::Duration;
    // Within the frame interval: coalesce.
    assert!(!draw_gate(Duration::from_millis(5)));
    assert!(!draw_gate(Duration::from_millis(15)));
    // At/after the interval: due.
    assert!(draw_gate(Duration::from_millis(16)));
    assert!(draw_gate(Duration::from_millis(50)));
}

#[test]
fn test_should_draw_now_input_bypasses_gate() {
    let mut app = test_app();
    // The fresh app wants a full first repaint — consume it.
    app.needs_full_redraw = false;
    // Just drew — frame gate closed.
    app.last_draw = std::time::Instant::now();
    app.chat_dirty = true;
    assert!(!app.should_draw_now(), "chat-only change coalesces");

    // Input arrives: immediate draw, gate bypassed.
    app.input_dirty = true;
    assert!(app.should_draw_now());
    assert!(!app.input_dirty, "input flag consumed");
    assert!(!app.chat_dirty, "chat flag consumed with the draw");

    // Nothing pending: no draw.
    assert!(!app.should_draw_now());
}

#[test]
fn test_should_draw_now_chat_dirty_frame_due() {
    let mut app = test_app();
    app.needs_full_redraw = false;
    app.chat_dirty = true;
    // Simulate the last draw 20ms ago — frame due.
    app.last_draw = std::time::Instant::now() - std::time::Duration::from_millis(20);
    assert!(app.should_draw_now());
    assert!(!app.chat_dirty, "dirty consumed by the draw");
    assert!(!app.should_draw_now());
}

#[test]
fn test_should_draw_now_full_redraw_immediate() {
    let mut app = test_app();
    app.last_draw = std::time::Instant::now();
    app.needs_full_redraw = true;
    assert!(app.should_draw_now());
}

#[test]
fn folded_text_paste_stays_on_one_row_and_sends_once_from_every_source() {
    use crate::app::intent::{FetchPayload, FetchResult};
    use crate::tui::{ClipboardEvent, ClipboardPayload};
    use crate::util::clipboard_paste::PasteOutcome;
    use crossterm::event::KeyCode;
    use ratatui::layout::Position;

    #[derive(Debug)]
    enum Source {
        Terminal,
        Osc,
        Local,
    }

    const MIB: usize = 1 << 20;
    let digits = "100\n".repeat(MIB / 4 - 1) + "1000";
    let dense = "x".to_owned() + &"\n".repeat(MIB - 2) + "x";
    let mut terminal = test_terminal(120, 40);
    let mut control = app_with_draft("前后");
    draw(&mut control, &mut terminal);
    let single_line_height = control.geometry.composer_rect().height;

    for source in [Source::Terminal, Source::Osc, Source::Local] {
        for (raw, normalized, extra_lines) in [
            (digits.as_str(), digits.as_str(), 262_143),
            (dense.as_str(), dense.as_str(), 1_048_574),
            ("a\rb\r\nc\nd", "a\nb\nc\nd", 3),
        ] {
            let case = format!("{source:?}, +{extra_lines} lines");
            let mut app = app_with_draft("前后");
            let mut terminal = test_terminal(120, 40);
            app.input.move_left();
            match source {
                Source::Terminal => app.handle_paste(raw),
                Source::Osc => app.handle_clipboard(ClipboardEvent::Delivered(
                    ClipboardPayload::Text(raw.into()),
                )),
                Source::Local => app.handle_fetch_result(FetchResult {
                    session_id: "test-session".into(),
                    payload: FetchPayload::ClipboardPaste(Ok(PasteOutcome::Text(raw.into()))),
                }),
            }
            draw(&mut app, &mut terminal);

            assert_eq!(
                app.geometry.composer_rect().height,
                single_line_height,
                "{case}"
            );
            let (x, y, _) = composer_text(&app);
            let chip_start = x + 2;
            let label = format!("[Pasted text #1 +{extra_lines} lines]");
            let chip_end = chip_start + label.len() as u16;
            let buffer = terminal.backend().buffer();
            let drawn_label: String = (chip_start..chip_end)
                .map(|col| buffer[(col, y)].symbol())
                .collect();
            assert_eq!(buffer[(x, y)].symbol(), "前", "{case}");
            assert_eq!(drawn_label, label, "{case}");
            assert_eq!(buffer[(chip_end, y)].symbol(), "后", "{case}");
            assert_eq!(
                frame_text(buffer).matches("[Pasted text #").count(),
                1,
                "{case}"
            );
            assert_eq!(
                terminal.get_cursor_position().unwrap(),
                Position::new(chip_end, y),
                "{case}"
            );

            app.handle_key(key(KeyCode::Char('!')));
            assert!(
                !app.drain_intents()
                    .into_iter()
                    .any(|intent| matches!(intent, AppIntent::SendMessage { .. })),
                "{case} sent before Enter"
            );
            app.handle_key(key(KeyCode::Enter));
            let mut sent = app
                .drain_intents()
                .into_iter()
                .filter_map(|intent| match intent {
                    AppIntent::SendMessage {
                        content, images, ..
                    } => Some((content, images)),
                    _ => None,
                });
            let (content, images) = sent.next().unwrap_or_else(|| panic!("{case} did not send"));
            assert!(sent.next().is_none(), "{case} sent more than once");
            let expected = format!("前{normalized}!后");
            assert!(content == expected, "{case} changed the submitted text");
            assert!(images.is_empty(), "{case}");
        }
    }
}

#[test]
fn a_draw_before_the_timer_runs_removes_an_expired_toast() {
    let mut app = test_app();
    let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 24)).unwrap();
    app.show_toast(Toast::info("expired-notice", std::time::Duration::ZERO));
    app.draw(&mut terminal).unwrap();
    assert!(app.toast.is_none());
    assert!(!terminal.backend().to_string().contains("expired-notice"));
}

#[tokio::test]
async fn only_timed_toasts_wake_the_loop_and_expire() {
    use std::time::Duration;
    use tokio::time::timeout;

    let mut app = test_app();
    let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 24)).unwrap();
    app.show_toast(Toast::persistent("Reconnecting", ToastKind::Warning));
    app.draw(&mut terminal).unwrap();
    app.chat_dirty = false;
    let wait = expire_toast(&mut app.toast, &mut app.chat_dirty);
    assert!(timeout(Duration::from_millis(20), wait).await.is_err());
    assert!(app.toast.is_some() && !app.chat_dirty);

    app.show_toast(Toast::info("Connected", Duration::from_millis(100)));
    app.draw(&mut terminal).unwrap();
    assert!(app.toast.is_some());
    app.chat_dirty = false;
    let wait = expire_toast(&mut app.toast, &mut app.chat_dirty);
    timeout(Duration::from_secs(1), wait).await.unwrap();
    assert!(app.chat_dirty);
    assert!(app.toast.is_none());
}

#[test]
fn test_invalidate_session_cache_clears_sessions() {
    let mut app = test_app();
    // Populate cache with a dummy session.
    app.popup.cache.sessions = vec![SessionCandidate {
        id: "s1".into(),
        title: "Test".into(),
        workspace: "/tmp".into(),
        status: "idle".into(),
        last_interaction: "2025-01-01T00:00:00Z".into(),
        pinned: false,
        parent: None,
        pin_added_at: None,
    }];
    app.popup.cache.sessions_fetched = true;
    assert!(app.popup.cache.has_sessions());

    app.invalidate_session_cache();
    assert!(!app.popup.cache.has_sessions());
    assert!(
        !app.popup.cache.sessions_fetched,
        "失效的是「抓过没有」，空列表也算抓过 —— 切换会话后必须重新抓"
    );
    assert!(app.popup.cache.sessions.is_empty());
}

#[test]
fn test_invalidate_session_cache_noop_when_empty() {
    let mut app = test_app();
    assert!(!app.popup.cache.has_sessions());
    app.invalidate_session_cache();
    assert!(!app.popup.cache.has_sessions());
}

// ── SyncSession replay: uncommitted projection, working state, ask ──
