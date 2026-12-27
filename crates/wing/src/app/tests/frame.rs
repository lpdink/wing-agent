//! The frame contract and the pointer priority — the two structures this
//! change made explicit.
//!
//! * `draw` records the geometry the input paths read; these tests render a
//!   real frame (`TestBackend`) and check the record against the layout, the
//!   widgets and the derived scrollbar geometry;
//! * the pointer's order of ownership is declared once
//!   ([`crate::app::mouse::POINTER_PRIORITY`]); these tests pin that order on a
//!   frame that has every region at once;
//! * the selection's invalidation rule is one predicate; these tests check that
//!   the frame and the release both read *that* predicate.

use super::support::*;
use crate::app::mouse::POINTER_PRIORITY;
use crate::app::mouse::PointerOwner;
use crate::app::*;
use crate::ui::chat_view::ChatCell;
use crate::ui::scrollbar;
use crate::ui::selection::SelectionRegion;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::{Terminal, backend::TestBackend};

/// A frame with every region at once: a chat that overflows (so the overlay
/// scrollbar exists) and a draft in the composer.
fn app_with_bar_and_draft() -> App {
    let mut app = app_with_draft("hello world");
    app.chat.push(ChatCell::AssistantMessage(
        (0..40)
            .map(|i| format!("msg {i}"))
            .collect::<Vec<_>>()
            .join("\n"),
    ));
    app
}

#[test]
fn test_draw_records_the_frame_it_laid_out() {
    let mut app = app_with_bar_and_draft();
    let mut terminal = test_terminal(80, 24);
    draw(&mut app, &mut terminal);

    // Whole frame: the terminal it was drawn into.
    assert_eq!(app.geometry.width(), 80);

    // Layout, as an independent fact: status bar row 0, chat band from row 1, then the composer card —
    // nothing else claims rows. The card's own top border is the boundary against the chat (the info
    // separator is gone: its read-out rides the card's bottom border).
    let band = app.geometry.chat_band();
    let composer = app.geometry.composer_rect();
    assert_eq!(band.y, 1, "the band starts right below the status bar");
    assert_eq!(band.x, 0);
    assert_eq!(band.width, 80, "the band spans the terminal");
    assert_eq!(
        composer.y,
        band.bottom(),
        "the composer's top border is the row right under the band"
    );
    assert_eq!(
        band.height + 1 + composer.height,
        24,
        "status + band + composer fill the terminal"
    );

    // Chat band vs. the rect the chat widget recorded: the content area plus
    // the gutter — two independent recorders agreeing on one frame.
    let content = app.chat.geometry().area;
    assert_eq!(band.x, content.x);
    assert_eq!(band.y, content.y);
    assert_eq!(band.height, content.height);
    assert_eq!(band.width - content.width, scrollbar::SCROLLBAR_GUTTER);
    assert_eq!(
        app.geometry.chat_height(),
        band.height as usize,
        "the band's height is what the page keys and the wheel step against"
    );

    // The bar is derived over that band: its column is the terminal's last one
    // and its track spans the band's rows.
    let geom = app.scrollbar_geometry().expect("content overflows");
    assert_eq!(geom.column, 79, "the terminal's last column");
    assert_eq!(geom.track_top, band.y);
    assert_eq!(geom.track_bottom, band.bottom() - 1);

    // Composer: the contract's block *is* the rect the widget recorded for
    // itself — the claim and the pointer mapping read the same screen.
    assert_eq!(composer, app.input.rendered_area());
    assert_eq!(
        (composer.x, composer.width),
        (crate::ui::input_area::chrome::CARD_MARGIN, 80 - 2),
        "the card floats inside its block: one column of air on each side"
    );
    for (x, y) in [
        (composer.x, composer.y),
        (composer.right() - 1, composer.bottom() - 1),
    ] {
        assert!(app.composer_contains(x, y), "({x},{y}) is the composer's");
    }
    assert!(!app.composer_contains(composer.right(), composer.y));
    assert!(!app.composer_contains(composer.x, composer.bottom()));

    // The two claimable regions are disjoint — the priority chain says a press
    // is offered to one of them, never to a position that is both.
    assert!(!band.intersects(composer));
}

#[test]
fn test_geometry_is_rebuilt_by_every_frame() {
    let mut app = app_with_tall_message();
    let mut terminal = test_terminal(40, 12);
    draw(&mut app, &mut terminal);
    let narrow = app.geometry.chat_band();
    assert_eq!(app.geometry.width(), 40);

    // A resize: the next frame records the new terminal and the band with it.
    let mut wide = test_terminal(100, 24);
    draw(&mut app, &mut wide);
    assert_eq!(app.geometry.width(), 100);
    let wide_band = app.geometry.chat_band();
    assert!(
        wide_band.width > narrow.width,
        "the band follows the terminal: {narrow:?} → {wide_band:?}"
    );
    assert!(wide_band.height > narrow.height);

    // A taller composer eats into the band — the layout is the frame's, not a
    // cached guess.
    app.input.set_text("one\ntwo\nthree");
    draw(&mut app, &mut wide);
    let shorter = app.geometry.chat_band();
    assert!(
        shorter.height < wide_band.height,
        "the composer grew, so the band shrank: {wide_band:?} → {shorter:?}"
    );
    assert_eq!(shorter.y, wide_band.y, "still right below the status bar");
    assert_eq!(app.geometry.chat_height(), shorter.height as usize);
    assert_eq!(
        app.input.rendered_area().y,
        shorter.bottom(),
        "the composer starts where the band ends"
    );
    assert_eq!(
        app.geometry.width(),
        100,
        "…and the frame is still the one that was drawn"
    );
}

/// 旁路卡片（`/btw`）的命中区是**画出来的那一帧**的记录：帧没画过 / 卡片没画 /
/// 卡片关掉，都不认领任何位置（旧矩形因此不会继续吃滚轮）。
#[test]
fn test_the_aside_card_geometry_is_recorded_by_the_frame_that_drew_it() {
    let mut app = test_app();
    app.clear_welcome();
    // 还没画过帧：没有卡片矩形，任何位置都不认领。
    assert!(app.geometry.aside().is_none());
    assert!(app.geometry.aside_at(10, 10).is_none());

    assert!(app.try_frontend_command("/btw why?"));
    app.drain_intents();
    let mut terminal = test_terminal(80, 24);
    draw(&mut app, &mut terminal);

    let geom = app.geometry.aside().expect("the card was drawn");
    // 记的是卡片自己的矩形（带内留过边距）：紧贴聊天带下面、与输入卡同宽同列。
    let band = app.geometry.chat_band();
    let margin = crate::ui::input_area::chrome::CARD_MARGIN;
    assert_eq!(geom.rect.y, band.bottom(), "the card band follows the chat");
    assert_eq!(geom.rect.x, margin);
    assert_eq!(geom.rect.width, 80 - 2 * margin);
    assert_eq!(
        geom.rect.height,
        crate::ui::aside_card::height(geom.total_lines, 24),
        "the recorded height is the one the layout gave the card"
    );
    assert_eq!(
        geom.rect.bottom(),
        app.geometry.composer_rect().y,
        "no gap between the card and the composer"
    );
    assert!(geom.total_lines >= 2, "Q 行 + 等待态占位");
    // 命中：矩形内认领，外面不认领。
    assert_eq!(app.geometry.aside_at(geom.rect.x, geom.rect.y), Some(geom));
    assert_eq!(
        app.geometry
            .aside_at(geom.rect.right() - 1, geom.rect.bottom() - 1),
        Some(geom)
    );
    assert!(
        app.geometry
            .aside_at(geom.rect.x - 1, geom.rect.y)
            .is_none()
    );
    assert!(
        app.geometry
            .aside_at(geom.rect.right(), geom.rect.y)
            .is_none(),
        "the right edge is outside (half-open)"
    );
    assert!(
        app.geometry
            .aside_at(geom.rect.x, geom.rect.y - 1)
            .is_none(),
        "the top edge is outside"
    );
    assert!(
        app.geometry
            .aside_at(geom.rect.x, geom.rect.bottom())
            .is_none()
    );

    // 关掉卡片再画一帧：记录清空，同一个位置不再属于卡片。
    app.handle_key(key(crossterm::event::KeyCode::Esc));
    assert!(app.aside_card().is_none());
    draw(&mut app, &mut terminal);
    assert!(app.geometry.aside().is_none(), "no card, no rect");
    assert!(app.geometry.aside_at(geom.rect.x, geom.rect.y).is_none());
}

/// 会话版式里 popup 占的排版行也会被挤（ratatui 让小 `Length` 段让位给 `Min`），
/// 列表窗口因此跟着被挤过的矩形收缩：走到末尾时高亮的那一条必须画在帧上。
#[test]
fn test_a_squeezed_popup_row_still_draws_the_selected_item() {
    let mut app = app_with_message();
    open_session_popup(&mut app, 12);
    // 14 行装不下 status(1) + chat(≥3) + 输入卡 + 12 行弹层：弹层行被挤到 7 行
    // = 3 条 session，比策略窗口（6 条）小。
    let mut terminal = test_terminal(100, 14);
    draw(&mut app, &mut terminal);
    // 前提断言必须看**画出来的**条数而不是 `popup.height()`（那是请求值，与排版
    // 结果无关）：没有它，版式一旦漂移（弹层重新拿到 12 行），本测试就会静默退化
    // 成恒真 —— 旧渲染循环下也能绿。
    let shown = frame_text(terminal.backend().buffer())
        .matches("session-")
        .count();
    assert!(
        (1..6).contains(&shown),
        "弹层行被挤过（画得出 {shown} 条，策略窗口 6 条）"
    );

    walk_popup_to_the_end(&mut app, 11);
    let mut terminal = test_terminal(100, 14);
    draw(&mut app, &mut terminal);
    let label = popup_selection_label(&app);
    let body = frame_text(terminal.backend().buffer());
    assert!(
        body.contains(&label),
        "选中的「{label}」要画得出来：\n{body}"
    );
}

fn app_with_popup_limit(limit: Option<usize>) -> App {
    let dir = super::images::TempDir::new("popup-config");
    let path = dir.path().join("config.yaml");
    let yaml = limit.map_or_else(
        || "{}".to_string(),
        |n| format!("layout: {{max_popup_rows: {n}}}"),
    );
    std::fs::write(&path, yaml).unwrap();
    let config = crate::config::AppConfig::load_from_path(&path);
    assert_eq!(config.layout.max_popup_rows, limit.unwrap_or(8));
    let mut app = App::new("test-session".into(), config, None);
    app.clear_welcome();
    app.chat.push(ChatCell::AssistantMessage(
        (0..100)
            .map(|i| format!("msg {i:02}"))
            .collect::<Vec<_>>()
            .join("\n"),
    ));
    app
}

fn popup_lines(app: &App, terminal: &Terminal<TestBackend>) -> Vec<(u16, String)> {
    let buf = terminal.backend().buffer();
    (app.geometry.composer_rect().bottom()..buf.area.bottom())
        .filter_map(|y| {
            let line: String = (buf.area.x..buf.area.right())
                .map(|x| buf[(x, y)].symbol())
                .collect();
            (!line.trim().is_empty()).then_some((y, line))
        })
        .collect()
}

fn assert_popup_highlight(app: &App, terminal: &Terminal<TestBackend>) {
    let label = popup_selection_label(app);
    let lines = popup_lines(app, terminal);
    let (y, _) = lines
        .iter()
        .find(|(_, text)| text.contains(&label))
        .unwrap_or_else(|| panic!("selection {label:?} missing from {lines:?}"));
    let x = app.geometry.composer_rect().x;
    assert_eq!(
        terminal.backend().buffer()[(x, *y)].bg,
        app.palette.selection_band()
    );
}

fn session_page_key(c: char) -> KeyEvent {
    KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL)
}

#[test]
fn popup_config_sets_candidate_rows_and_chat_space() {
    let chat_lines = |terminal: &Terminal<TestBackend>| {
        frame_text(terminal.backend().buffer())
            .matches("msg ")
            .count()
    };
    let mut default = None;
    let mut terminal = test_terminal(100, 40);
    for (limit, command_rows, session_rows) in [
        (None, 8, 12),
        (Some(8), 8, 12),
        (Some(1), 1, 2),
        (Some(2), 2, 4),
        (Some(10), 10, 12),
    ] {
        let mut command = app_with_popup_limit(limit);
        command.handle_key(key(KeyCode::Char('/')));
        draw(&mut command, &mut terminal);
        let commands = popup_lines(&command, &terminal);
        assert_eq!(commands.len(), command_rows, "command rows at {limit:?}");
        assert!(commands[0].1.contains("/agents"));
        if command_rows > 1 {
            assert!(commands[1].1.contains("/btw"));
        }
        let command_chat = usize::from(command.geometry.chat_band().height);
        let command_messages = chat_lines(&terminal);

        let mut session = app_with_popup_limit(limit);
        open_session_popup(&mut session, 12);
        draw(&mut session, &mut terminal);
        let sessions = popup_lines(&session, &terminal);
        assert_eq!(sessions.len(), session_rows, "session rows at {limit:?}");
        assert_eq!(
            sessions
                .iter()
                .filter(|(_, line)| line.contains("session-"))
                .count(),
            session_rows / 2
        );
        let session_chat = usize::from(session.geometry.chat_band().height);
        let session_messages = chat_lines(&terminal);

        let baseline = default.get_or_insert((
            command_chat,
            command_messages,
            session_chat,
            session_messages,
        ));
        assert_eq!(
            (command_chat + command_rows, command_messages + command_rows),
            (baseline.0 + 8, baseline.1 + 8)
        );
        assert_eq!(
            (session_chat + session_rows, session_messages + session_rows),
            (baseline.2 + 12, baseline.3 + 12)
        );
    }
}

#[test]
fn popup_config_pages_with_or_without_a_frame_between_keys() {
    for (draw_first, draw_between) in [(true, true), (true, false), (false, false)] {
        let mut app = app_with_popup_limit(Some(2));
        open_session_popup(&mut app, 12);
        let (rows, state, ..) = app.popup.active.render_data().unwrap();
        assert_eq!((rows.len(), state.selected), (12, 0));
        let ids: Vec<_> = rows.iter().map(|row| row.name.clone()).collect();
        let mut terminal = test_terminal(100, 40);
        if draw_first {
            draw(&mut app, &mut terminal);
            assert_popup_highlight(&app, &terminal);
        }
        assert!(app.drain_intents().is_empty());
        for (c, selected) in [('d', 2), ('d', 4), ('u', 2)] {
            app.handle_key(session_page_key(c));
            assert_eq!(
                app.popup.active.selected_name(),
                Some(ids[selected].as_str())
            );
            if draw_between {
                draw(&mut app, &mut terminal);
                assert_popup_highlight(&app, &terminal);
            }
        }
        draw(&mut app, &mut terminal);
        assert_popup_highlight(&app, &terminal);
        assert!(app.drain_intents().is_empty());
    }
}

#[test]
fn popup_config_pages_from_the_reselected_id_after_refresh() {
    let mut app = app_with_popup_limit(Some(2));
    open_session_popup(&mut app, 12);
    app.handle_key(session_page_key('d'));
    let anchor = app.popup.active.selected_name().unwrap().to_owned();
    let sessions = (0..12)
        .map(|i| {
            let tags = if i == 11 {
                vec![crate::shared::pinning::PIN_TAG]
            } else {
                vec![]
            };
            wing_api_client::models::SessionListRow {
                info: serde_json::from_value(serde_json::json!({
                    "id": format!("sess-{i:02}"),
                    "name": format!("session-{i:02}"),
                    "workspace": "/ws/wing",
                    "status": "idle",
                    "last_interaction": "2026-01-01T00:00:00",
                    "tags": tags,
                }))
                .unwrap(),
                sort_time: 0.0,
            }
        })
        .collect();
    let generation = app.session_sidebar.watch_action(true).unwrap();
    app.handle_fetch_result(crate::app::intent::FetchResult {
        session_id: "test-session".into(),
        payload: crate::app::intent::FetchPayload::SessionListWatch {
            generation,
            result: Ok(wing_api_client::models::SessionListSnapshot {
                generation,
                seq: 0,
                sessions,
            }),
        },
    });
    let (rows, state, ..) = app.popup.active.render_data().unwrap();
    assert_eq!(rows[0].name, "sess-11");
    assert_eq!(state.selected, 3, "the pinned row moved the anchor down");
    assert_eq!(rows[state.selected].name, anchor);
    let next = rows[5].name.clone();
    app.handle_key(session_page_key('d'));
    assert_eq!(app.popup.active.selected_name(), Some(next.as_str()));
    let mut terminal = test_terminal(100, 40);
    draw(&mut app, &mut terminal);
    assert_popup_highlight(&app, &terminal);
    assert!(app.drain_intents().is_empty());
}

#[test]
fn popup_config_preview_and_discard_keep_the_selection() {
    let mut app = app_with_popup_limit(None);
    app.handle_key(key(KeyCode::Char('/')));
    app.config_snapshot = Some(app.config.clone());
    let mut terminal = test_terminal(100, 40);
    draw(&mut app, &mut terminal);
    assert_eq!(popup_lines(&app, &terminal).len(), 8);
    app.handle_key(key(KeyCode::Up));
    let last = app.popup.active.selected_name().unwrap().to_owned();
    assert_ne!(last, "/agents");
    app.apply_settings_preview(&serde_json::json!({"layout": {"max_popup_rows": 2}}));
    draw(&mut app, &mut terminal);
    assert_eq!(popup_lines(&app, &terminal).len(), 2);
    assert_eq!(app.popup.active.selected_name(), Some(last.as_str()));
    assert_popup_highlight(&app, &terminal);
    for (code, expected) in [
        (KeyCode::Down, "/agents"),
        (KeyCode::Down, "/btw"),
        (KeyCode::Down, "/clear"),
        (KeyCode::Up, "/btw"),
        (KeyCode::Up, "/agents"),
        (KeyCode::Up, last.as_str()),
    ] {
        app.handle_key(key(code));
        draw(&mut app, &mut terminal);
        assert_eq!(popup_lines(&app, &terminal).len(), 2);
        assert_eq!(app.popup.active.selected_name(), Some(expected));
        assert_popup_highlight(&app, &terminal);
    }
    app.restore_config_snapshot();
    draw(&mut app, &mut terminal);
    assert_eq!(popup_lines(&app, &terminal).len(), 8);
    assert_eq!(app.popup.active.selected_name(), Some(last.as_str()));
    assert_popup_highlight(&app, &terminal);
    assert!(app.drain_intents().is_empty());
}

#[test]
fn popup_config_applies_to_copy_candidates_and_keeps_the_newest_selected() {
    let mut app = app_with_popup_limit(Some(2));
    app.chat.clear();
    for i in 1..=5 {
        app.chat
            .push(ChatCell::AssistantMessage(format!("reply {i:02}")));
    }
    app.refresh_copy_candidates();
    app.input.set_text("/copy ");
    app.update_popup_from_input();
    let mut terminal = test_terminal(100, 40);
    draw(&mut app, &mut terminal);
    let lines = popup_lines(&app, &terminal);
    assert_eq!(lines.len(), 2);
    assert!(lines[0].1.contains("reply 04"));
    assert!(lines[1].1.contains("reply 05"));
    assert_eq!(app.popup.active.selected_name(), Some("5"));
    assert_popup_highlight(&app, &terminal);
    assert!(app.drain_intents().is_empty());
}

#[test]
fn popup_config_keeps_session_headers_and_limits_search_results() {
    let mut app = app_with_popup_limit(Some(2));
    open_session_popup(&mut app, 12);
    for session in &mut app.popup.cache.sessions[1..] {
        session.parent = Some("sess-00".into());
    }
    app.update_popup_from_input();
    app.handle_key(key(KeyCode::Right));
    let mut terminal = test_terminal(100, 40);
    draw(&mut app, &mut terminal);
    let titled = popup_lines(&app, &terminal);
    assert_eq!(titled.len(), 5);
    assert!(titled[0].1.contains("session-00 · ← back"));
    assert_popup_highlight(&app, &terminal);

    app.input.set_text("/ss session");
    app.update_popup_from_input();
    draw(&mut app, &mut terminal);
    assert_eq!(popup_lines(&app, &terminal).len(), 4);
    app.input.set_text("/ss nonmatching");
    app.update_popup_from_input();
    draw(&mut app, &mut terminal);
    assert!(popup_lines(&app, &terminal).is_empty());
    assert!(app.drain_intents().is_empty());
}

#[test]
fn popup_config_preserves_first_snapshot_status_rows() {
    let mut app = app_with_popup_limit(Some(1));
    let mut terminal = test_terminal(100, 40);
    app.input.set_text("/ss");
    let mut assert_status = |app: &mut App, expected: &str| {
        app.update_popup_from_input();
        draw(app, &mut terminal);
        let lines = popup_lines(app, &terminal);
        assert_eq!(lines.len(), 1);
        assert!(lines[0].1.replace(' ', "").contains(expected), "{lines:?}");
    };
    let generation = app.session_sidebar.watch_action(true).unwrap();
    assert_status(&mut app, "会话列表加载中");
    app.session_sidebar
        .finish_watch(generation, Err("synthetic list failure".into()));
    assert_status(&mut app, "会话列表更新失败");
    app.set_connected(false);
    assert_status(&mut app, "离线，等待重连");
    assert!(app.drain_intents().is_empty());
}

#[test]
fn popup_config_caps_commands_to_available_room() {
    let mut app = app_with_popup_limit(Some(usize::MAX));
    app.handle_key(key(KeyCode::Char('/')));
    app.handle_key(key(KeyCode::Up));
    let mut terminal = test_terminal(100, 14);
    draw(&mut app, &mut terminal);
    let room = 14 - 1 - 3 - app.geometry.composer_rect().height;
    assert_eq!(app.geometry.chat_band().height, 3);
    assert_eq!(popup_lines(&app, &terminal).len(), usize::from(room));
    assert_popup_highlight(&app, &terminal);
}

#[test]
fn popup_config_keeps_the_command_selection_visible_on_a_seven_row_screen() {
    let mut app = app_with_popup_limit(None);
    let mut terminal = test_terminal(100, 7);
    app.handle_key(key(KeyCode::Char('/')));
    for expected in ["/agents", "/btw", "/clear"] {
        draw(&mut app, &mut terminal);
        let (x, y, _) = composer_text(&app);
        assert_eq!(
            terminal.backend().buffer()[(x, y)].symbol(),
            "/",
            "{}",
            frame_text(terminal.backend().buffer())
        );
        assert_eq!(app.popup.active.selected_name(), Some(expected));
        assert_popup_highlight(&app, &terminal);
        app.handle_key(key(KeyCode::Down));
    }
    assert!(app.drain_intents().is_empty());
}

#[test]
fn popup_config_keeps_a_complete_selected_session_on_a_short_screen() {
    let mut app = app_with_popup_limit(Some(2));
    open_session_popup(&mut app, 12);
    let (rows, ..) = app.popup.active.render_data().unwrap();
    let first = rows[0].name.clone();
    let third = rows[2].name.clone();
    let mut terminal = test_terminal(100, 8);
    for (key, expected) in [
        (None, first.as_str()),
        (Some('d'), third.as_str()),
        (Some('u'), first.as_str()),
    ] {
        if let Some(key) = key {
            app.handle_key(session_page_key(key));
        }
        draw(&mut app, &mut terminal);
        let lines = popup_lines(&app, &terminal);
        assert_eq!(lines.len(), 2, "one complete double-line candidate");
        assert!(lines[0].1.contains("/ws/wing"));
        assert_eq!(app.popup.active.selected_name(), Some(expected));
        assert_popup_highlight(&app, &terminal);
    }
    assert!(app.drain_intents().is_empty());
}

#[test]
fn popup_config_caps_the_splash_without_moving_it() {
    let mut app = test_app();
    let mut terminal = test_terminal(100, 30);
    draw(&mut app, &mut terminal);
    let before = app.geometry.composer_rect();
    app.config.layout.max_popup_rows = 2;
    app.handle_key(key(KeyCode::Char('/')));
    draw(&mut app, &mut terminal);
    assert_eq!(app.geometry.composer_rect(), before);
    assert_eq!(popup_lines(&app, &terminal).len(), 2);
    assert_popup_highlight(&app, &terminal);
}

#[test]
fn test_unframed_geometry_claims_nothing_and_keeps_the_editor_width() {
    // Nothing has been drawn: no region can be claimed — a press *and* a drag
    // and a release must all be no-ops, exactly like the unwritten frame.
    let mut app = app_with_bar_and_draft();
    assert!(app.pointer_owner(2, 2).is_none());
    assert!(app.pointer_owner(5, 11).is_none());
    assert_eq!(app.handle_mouse(press((2, 2))), MouseOutcome::Ignored);
    assert_eq!(app.handle_mouse(drag((2, 2))), MouseOutcome::Ignored);
    assert_eq!(app.handle_mouse(release((2, 2))), MouseOutcome::Ignored);
    assert!(!app.selection.is_press_active());
    assert!(app.drain_intents().is_empty());

    // The pre-first-frame contract, pinned: the composer's editor keeps the
    // canonical width it had before the first frame (the value the replaced
    // field started with) …
    assert_eq!(app.geometry.width(), 80);
    // … while the band is empty (the replaced `visible_height` started at 20 —
    // deliberately not carried over, see `FrameGeometry::default`) and the
    // composer accepts nothing.
    assert_eq!(app.geometry.chat_height(), 0);
    assert_eq!(app.geometry.chat_band(), ratatui::layout::Rect::default());
    assert!(!app.composer_contains(0, 11));
    assert!(app.scrollbar_geometry().is_none(), "no band, no bar");

    // What the empty band *means* for the paths that read its height. Only the
    // tests can get here: `run_app` draws before it reads an event, and with no
    // content yet the two implementations agree anyway (max_scroll == 0).
    let mut app = test_app();
    app.chat.last_total = 100;
    app.chat.scroll_offset = 78;
    app.chat.scroll_up(0); // reading state, offset unchanged

    // The wheel: up is height-independent, down steps its three lines and
    // clamps at the *content height* (`max_scroll = last_total - 0`), not at
    // the 20-row band the replaced field assumed.
    app.handle_mouse(wheel_up());
    assert_eq!(app.chat.scroll_position(), 75);
    app.handle_mouse(wheel_down());
    assert_eq!(app.chat.scroll_position(), 78);
    app.chat.scroll_offset = 98;
    app.handle_mouse(wheel_down());
    assert_eq!(
        app.chat.scroll_position(),
        100,
        "clamped at the content height"
    );
    assert!(
        app.chat.is_at_bottom(),
        "the zero-tall bottom edge is the content end"
    );

    // The page keys: `page = chat_height() - 2` saturates to 0, so a page step
    // moves nothing in either direction (the follow state is still left behind
    // — that part does not depend on the height).
    let mut app = test_app();
    app.chat.last_total = 100;
    app.chat.scroll_offset = 90;
    app.chat.scroll_up(0);
    app.handle_key(key(crossterm::event::KeyCode::PageUp));
    assert_eq!(
        app.chat.scroll_position(),
        90,
        "a zero-height page steps nothing"
    );
    app.handle_key(key(crossterm::event::KeyCode::PageDown));
    assert_eq!(app.chat.scroll_position(), 90, "…in either direction");
    assert!(
        !app.chat.is_at_bottom(),
        "and it does not re-arm follow either"
    );
}

#[test]
fn test_pointer_priority_is_declared_once_and_in_order() {
    // The declaration itself: the array order **is** the priority order.
    assert_eq!(
        POINTER_PRIORITY,
        [
            PointerOwner::Scrollbar,
            PointerOwner::SessionSidebar,
            PointerOwner::Composer,
            PointerOwner::Chat,
            PointerOwner::StatusBar
        ]
    );

    let mut app = app_with_bar_and_draft();
    let mut terminal = test_terminal(80, 24);
    draw(&mut app, &mut terminal);
    let band = app.geometry.chat_band();
    let content = app.chat.geometry().area;
    let geom = app.scrollbar_geometry().expect("content overflows");
    let composer = app.input.rendered_area();

    // 1. The bar's own column, inside the band's rows: the bar wins over the band it overprints — the
    //    position *is* inside the band rect (which includes the gutter) and still resolves to the bar,
    //    because the Scrollbar rung is declared above the Chat one.
    assert!(
        band.contains(ratatui::layout::Position::new(geom.column, geom.track_top)),
        "the bar's column belongs to the band rect: {band:?}"
    );
    assert_eq!(
        app.pointer_owner(geom.column, geom.track_top),
        Some(PointerOwner::Scrollbar)
    );
    assert_eq!(
        app.pointer_chain(geom.column, geom.track_top)
            .collect::<Vec<_>>(),
        vec![PointerOwner::Scrollbar],
        "the chain holds the claiming owners, in declaration order"
    );
    // 2. The band elsewhere: the chat (its content rect, gutter excluded).
    assert_eq!(
        app.pointer_owner(content.x, content.y),
        Some(PointerOwner::Chat)
    );
    assert_eq!(
        app.pointer_owner(content.right() - 1, content.bottom() - 1),
        Some(PointerOwner::Chat),
        "the content's last column is still the chat's, not the bar's"
    );
    // The gutter's blank column belongs to nobody: the bar owns only its own
    // column, and the chat only its content rect.
    assert_eq!(app.pointer_owner(content.right(), content.y), None);
    assert_eq!(
        app.pointer_chain(content.right(), content.y).count(),
        0,
        "nobody claims the gutter's blank column"
    );
    // 3. The composer block, below the band (the card's frame included: a
    //    press on it belongs to the composer — the mapping inside is what
    //    decides there is no text under it).
    assert_eq!(
        app.pointer_owner(composer.x + 1, composer.y),
        Some(PointerOwner::Composer)
    );
    // 4. The status bar's own row: its two hot targets (the session id and the
    //    pin face) are the bar's; every other cell up there is nobody's.
    assert_eq!(
        app.pointer_owner(band.x, 0),
        None,
        "the brand cell is inert"
    );
    let regions = app.geometry.status_regions();
    let id = regions.session_id.expect("the id cell was drawn");
    let pin = regions.pin.expect("the pin face was drawn");
    assert_eq!(id.y, 0, "the id lives in the status bar row");
    assert_eq!(pin.y, 0);
    assert_eq!(app.pointer_owner(id.x, 0), Some(PointerOwner::StatusBar));
    assert_eq!(app.pointer_owner(pin.x, 0), Some(PointerOwner::StatusBar));
    assert_eq!(
        app.pointer_chain(pin.x, 0).collect::<Vec<_>>(),
        vec![PointerOwner::StatusBar],
        "and nothing else claims it"
    );

    // The press path consumes exactly these verdicts: the bar's position grabs
    // the bar (and starts no selection), the composer's position starts a
    // composer selection.
    assert_eq!(
        app.handle_mouse(press((geom.column, geom.track_top))),
        MouseOutcome::Immediate
    );
    assert!(app.scrollbar.dragging);
    assert!(!app.selection.is_press_active());
    app.handle_mouse(release((geom.column, geom.track_top)));

    let (text_x, text_y) = app.input.text_origin();
    assert_eq!(
        app.handle_mouse(press((text_x + 1, text_y))),
        MouseOutcome::Immediate
    );
    assert_eq!(app.selection.region(), Some(SelectionRegion::Composer));
}

#[test]
fn test_at_most_one_owner_claims_any_position() {
    use crate::config::SidebarSide;

    for (width, side, popup) in [
        (80, None, false),
        (111, Some(SidebarSide::Left), false),
        (111, Some(SidebarSide::Right), false),
        (111, Some(SidebarSide::Left), true),
        (111, Some(SidebarSide::Right), true),
    ] {
        let mut app = app_with_bar_and_draft();
        let mut terminal = test_terminal(width, 24);
        draw(&mut app, &mut terminal);
        if let Some(side) = side {
            app.config.layout.session_sidebar.side = side;
            app.toggle_session_sidebar();
        }
        if popup {
            open_session_popup(&mut app, 3);
        }
        draw(&mut app, &mut terminal);
        assert_eq!(app.popup.height() > 0, popup);
        let mut seen = Vec::new();
        for row in 0..24 {
            for column in 0..width {
                let mut owners = app.pointer_chain(column, row);
                let owner = owners.next();
                assert!(
                    owners.next().is_none(),
                    "{side:?}, popup={popup}: multiple owners at ({column},{row})"
                );
                if let Some(owner) = owner
                    && !seen.contains(&owner)
                {
                    seen.push(owner);
                }
            }
        }
        for owner in [
            PointerOwner::Scrollbar,
            PointerOwner::Chat,
            PointerOwner::StatusBar,
        ] {
            assert!(
                seen.contains(&owner),
                "{side:?}, popup={popup}: missing {owner:?}"
            );
        }
        assert_eq!(seen.contains(&PointerOwner::SessionSidebar), side.is_some());
        assert_eq!(seen.contains(&PointerOwner::Composer), !popup);
    }
}

#[test]
fn test_the_composer_claim_reads_the_modal_lane_guard() {
    let mut app = app_with_draft("hello world");
    let mut terminal = test_terminal(40, 12);
    draw(&mut app, &mut terminal);
    let composer = app.input.rendered_area();
    let at = (composer.x + 1, composer.y);
    let band = app.geometry.chat_band();
    assert_eq!(app.pointer_owner(at.0, at.1), Some(PointerOwner::Composer));

    // A keyboard-owning modal: the same position drops out of the chain …
    app.register_ask_panel(single_choice_panel("ask-req", &["one", "two"]));
    draw(&mut app, &mut terminal);
    assert!(
        app.composer_pointer_blocked(),
        "the guard is the modal lane's, not re-derived here"
    );
    assert_eq!(app.pointer_owner(at.0, at.1), None);
    // … while the chat band (and the wheel) stay the chat's.
    assert_eq!(
        app.pointer_owner(band.x + 1, band.y + 1),
        Some(PointerOwner::Chat)
    );
    assert_eq!(
        app.handle_mouse(press((at.0, at.1))),
        MouseOutcome::Ignored,
        "a press under a modal starts nothing"
    );
    assert!(!app.selection.is_press_active());
}

#[test]
fn test_the_invalidation_rule_is_one_predicate() {
    // Chat trigger — a structural change lands between two frames: the
    // predicate sees it, and the frame acts on it.
    let mut app = app_with_tall_message();
    let mut terminal = test_terminal(40, 12);
    draw(&mut app, &mut terminal);
    let band = app.chat.geometry().area;
    app.handle_mouse(press((band.x + 2, band.y + 1)));
    app.handle_mouse(drag((band.x + 6, band.y + 2)));
    assert!(
        !app.selection
            .needs_abort(|region| app.selection_fingerprint(region)),
        "an untouched frame matches the recorded fingerprint"
    );

    app.chat.push(ChatCell::SystemMessage("new cell".into()));
    assert!(
        app.selection
            .needs_abort(|region| app.selection_fingerprint(region)),
        "the predicate sees the stale fingerprint"
    );
    draw(&mut app, &mut terminal);
    assert!(
        !app.selection.is_press_active(),
        "…and the frame aborts the gesture"
    );
    assert!(app.drain_intents().is_empty(), "nothing is copied");

    // Chat trigger — the same change landing in the release's own loop iteration (no frame in between):
    // the release reads the same predicate and copies nothing, where the normal path would copy the span.
    // The frame after the press is what snapshots the rows the copy would read.
    let mut app = app_with_tall_message();
    draw(&mut app, &mut terminal);
    app.handle_mouse(press((band.x + 2, band.y + 1)));
    app.handle_mouse(drag((band.x + 6, band.y + 2)));
    draw(&mut app, &mut terminal);
    app.chat.push(ChatCell::SystemMessage("new cell".into()));
    assert_eq!(
        app.handle_mouse(release((band.x + 6, band.y + 2))),
        MouseOutcome::Immediate,
        "the release reads the same predicate"
    );
    assert!(!app.selection.is_press_active());
    assert!(
        app.drain_intents().is_empty(),
        "a stale gesture copies nothing"
    );

    // Chat non-trigger — streamed text growth rewrites a cell without moving
    // any row, so the fingerprint stays equal.
    let mut app = test_app();
    app.clear_welcome();
    app.chat.push(ChatCell::AssistantMessage(
        (0..30)
            .map(|i| format!("line-{i}"))
            .collect::<Vec<_>>()
            .join("\n"),
    ));
    draw(&mut app, &mut terminal);
    let band = app.chat.geometry().area;
    app.handle_mouse(press((band.x + 2, band.y + 1)));
    app.handle_mouse(drag((band.x + 6, band.y + 2)));
    app.chat
        .append_to_last_assistant("\nand more streaming text");
    assert!(
        !app.selection
            .needs_abort(|region| app.selection_fingerprint(region)),
        "streaming growth must not abort the drag"
    );

    // Composer — the other variant of the same predicate: an edit moves the
    // text under the anchor, nothing else does.
    let mut app = app_with_draft("hello world");
    draw(&mut app, &mut terminal);
    let (text_x, text_y) = app.input.text_origin();
    app.handle_mouse(press((text_x + 3, text_y)));
    app.handle_mouse(drag((text_x + 7, text_y)));
    assert!(
        !app.selection
            .needs_abort(|region| app.selection_fingerprint(region)),
        "an untouched draft is stable"
    );
    app.input.set_text("changed");
    assert!(
        app.selection
            .needs_abort(|region| app.selection_fingerprint(region)),
        "an edit invalidates a draft-anchored gesture"
    );
}
