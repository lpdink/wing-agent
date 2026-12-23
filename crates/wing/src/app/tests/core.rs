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
