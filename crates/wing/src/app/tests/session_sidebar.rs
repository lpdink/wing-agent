use chrono::{Days, Local};
use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseEventKind};
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use ratatui::layout::Position;
use serde_json::json;
use tokio::time::Instant;
use wing_api_client::models::{SessionInfo, SessionListDelta, SessionListRow, SessionListSnapshot};

use super::support::*;
use crate::app::images::Images;
use crate::app::mouse::PointerOwner;
use crate::app::{App, AppIntent, MouseOutcome};
use crate::config::{AppConfig, SidebarSide};
use crate::protocol::{SessionStatus, WingEvent};
use crate::ui::chat_view::ChatCell;
use crate::ui::session_sidebar::RowAction;

fn row(id: &str, parent: Option<&str>, status: &str, last_interaction: &str) -> SessionInfo {
    serde_json::from_value(json!({
        "id": id,
        "name": id,
        "workspace": "/projects/wing-agent",
        "parent_session_id": parent,
        "status": status,
        "last_interaction": last_interaction,
    }))
    .unwrap()
}

fn feed(app: &mut App, sessions: Vec<SessionInfo>) {
    app.session_sidebar.connection_changed(false);
    app.session_sidebar.connection_changed(true);
    let generation = app
        .session_sidebar
        .watch_action(true)
        .expect("the subscription is due");
    let sessions = sessions
        .into_iter()
        .map(|info| SessionListRow {
            info,
            sort_time: 0.0,
        })
        .collect();
    app.session_sidebar.finish_watch(
        generation,
        Ok(SessionListSnapshot {
            generation,
            seq: 0,
            sessions,
        }),
    );
}

fn refresh(app: &mut App, sessions: Vec<SessionInfo>) {
    feed(app, sessions);
}

fn visible_hit(app: &App, id: &str, action: RowAction) -> Option<(u16, u16)> {
    let frame = &app.session_sidebar.frame;
    (frame.area.y..frame.area.bottom())
        .flat_map(|y| (frame.area.x..frame.area.right()).map(move |x| (x, y)))
        .find(|&(x, y)| frame.hit(Position::new(x, y)) == Some((id, action)))
}

fn click(app: &mut App, at: (u16, u16)) -> MouseOutcome {
    app.handle_mouse(press(at));
    app.handle_mouse(release(at))
}

#[test]
fn startup_toggle_and_resize_use_the_conversation_width() {
    let mut app = app_with_draft(&"x".repeat(90));
    let mut wide = test_terminal(104, 24);
    draw(&mut app, &mut wide);
    assert!(app.session_sidebar.frame.area.is_empty());
    let original = app.input.rendered_area();

    app.handle_key(key(KeyCode::F(2)));
    app.handle_key(KeyEvent::new_with_kind(
        KeyCode::F(2),
        KeyModifiers::NONE,
        KeyEventKind::Repeat,
    ));
    draw(&mut app, &mut wide);
    let left = app.session_sidebar.frame.area;
    assert_eq!((left.x, left.y, left.width), (0, 1, 24));
    assert_eq!(app.geometry.chat_band().x, left.right());
    assert!(app.input.rendered_area().x >= left.right());
    assert!(app.input.rendered_area().height > original.height);
    assert_eq!(app.input.text(), "x".repeat(90));

    app.apply_settings_preview(&json!({"layout": {"session_sidebar": {"side": "right"}}}));
    draw(&mut app, &mut wide);
    let right = app.session_sidebar.frame.area;
    assert_eq!(right.right(), 104);
    assert_eq!(app.geometry.chat_band().right(), right.x);
    assert!(app.input.rendered_area().right() <= right.x);
    assert_eq!(
        app.pointer_owner(right.x, 3),
        Some(PointerOwner::SessionSidebar)
    );

    let mut narrow = test_terminal(83, 24);
    draw(&mut app, &mut narrow);
    assert!(app.session_sidebar.frame.area.is_empty());
    assert_eq!(app.geometry.chat_band().width, 83);
    draw(&mut app, &mut wide);
    assert_eq!(app.session_sidebar.frame.area, right);

    app.handle_key(key(KeyCode::F(2)));
    draw(&mut app, &mut wide);
    assert!(app.session_sidebar.frame.area.is_empty());
    assert_eq!(app.input.rendered_area(), original);
    assert_eq!(app.config.layout.session_sidebar.side, SidebarSide::Right);
    assert!(!app.config.layout.session_sidebar.default_open);

    let mut narrow = test_terminal(104, 7);
    draw(&mut app, &mut narrow);
    app.handle_key(key(KeyCode::F(2)));
    assert!(app.toast.is_some());
    draw(&mut app, &mut narrow);
    assert!(app.session_sidebar.frame.area.is_empty());
}

#[test]
fn right_sidebar_discloses_children_and_switches_through_the_snapshot_commit() {
    let config: AppConfig = serde_json::from_value(json!({
        "layout": {"session_sidebar": {"default_open": true, "side": "right", "width": 36}},
        "colors": {"preset": "light"},
    }))
    .unwrap();
    let mut app = App::new("test-session".into(), config, None);
    let mut terminal = test_terminal(120, 20);
    app.input.set_text("keep this draft");
    let mut parent = row("Project", None, "inactive", "2026-01-01T14:30:00");
    parent.tags.push("pin".into());
    refresh(
        &mut app,
        vec![
            parent,
            row("Waiting", Some("Project"), "waiting", "2026-01-01T14:24:00"),
            row("Running", Some("Project"), "working", "2026-01-01T14:26:00"),
        ],
    );
    draw(&mut app, &mut terminal);
    let text = frame_text(terminal.backend().buffer());
    assert!(text.contains("Project ★"), "{text}");
    assert!(text.contains("▸2 ?1 ●1"), "{text}");
    assert!(visible_hit(&app, "Waiting", RowAction::Open).is_none());
    let current = visible_hit(&app, "test-session", RowAction::Open).unwrap();
    assert_eq!(
        terminal.backend().buffer()[current].bg,
        app.palette().surface
    );
    assert_eq!(click(&mut app, current), MouseOutcome::Ignored);

    let disclosure = visible_hit(&app, "Project", RowAction::ToggleChildren).unwrap();
    assert_eq!(click(&mut app, disclosure), MouseOutcome::Immediate);
    draw(&mut app, &mut terminal);
    let text = frame_text(terminal.backend().buffer());
    assert!(text.contains("? Waiting"), "{text}");
    assert!(text.contains("● Running"), "{text}");
    assert!(text.contains("wing-agent · 01-01 14:30"), "{text}");
    assert!(app.drain_intents().is_empty());
    let (x, y) = visible_hit(&app, "Waiting", RowAction::Open).unwrap();
    assert_eq!(click(&mut app, (x, y + 1)), MouseOutcome::Immediate);
    assert!(
        matches!(app.drain_intents().as_slice(), [AppIntent::ResumeSession { session_id }] if session_id == "Waiting")
    );
    assert_eq!(app.session_id(), Some("test-session"));
    assert_eq!(app.input.text(), "keep this draft");

    app.await_session_snapshot("Waiting".into());
    assert_eq!(click(&mut app, (x, y)), MouseOutcome::Ignored);
    let mut event =
        sync_event_with_status(SessionStatus::Waiting, vec![], None, vec![], vec![], None);
    if let WingEvent::SyncSession(snapshot) = &mut event {
        snapshot.session_id = "Waiting".into();
    }
    app.handle_event(event);
    draw(&mut app, &mut terminal);
    assert_eq!(app.session_id(), Some("Waiting"));
    let current = visible_hit(&app, "Waiting", RowAction::Open).unwrap();
    assert_eq!(
        terminal.backend().buffer()[current].bg,
        app.palette().surface
    );
    let text = frame_text(terminal.backend().buffer());
    assert!(text.contains("? Waiting"), "{text}");

    app.status.session_name = Some("Stale title".into());
    app.status.workdir = Some("/projects/stale-workspace".into());
    app.await_session_snapshot("empty-session".into());
    let mut event = sync_event(vec![], None, vec![], vec![], None);
    if let WingEvent::SyncSession(snapshot) = &mut event {
        snapshot.session_id = "empty-session".into();
    }
    app.handle_event(event);
    draw(&mut app, &mut terminal);
    let text = frame_text(terminal.backend().buffer());
    assert!(text.contains("empty-session"), "{text}");
    assert!(!text.contains("Stale title"), "{text}");
    assert!(!text.contains("stale-workspace"), "{text}");
}

#[test]
fn wheel_routing_and_press_identity_survive_refreshes() {
    let mut app = app_with_message();
    app.chat
        .push(ChatCell::AssistantMessage("history\n".repeat(80)));
    app.toggle_session_sidebar();
    let mut terminal = test_terminal(104, 14);
    let mut sessions: Vec<_> = (0..20)
        .map(|i| row(&format!("row-{i:02}"), None, "idle", ""))
        .collect();
    sessions.push(row("test-session", None, "idle", "2000-01-01T10:00:00"));
    refresh(&mut app, sessions.clone());
    draw(&mut app, &mut terminal);
    assert!(frame_text(terminal.backend().buffer()).contains("1–5/21"));
    let chat = app.chat.scroll_position();
    let mut wheel = wheel_up();
    wheel.column = 60;
    wheel.row = 3;
    app.handle_mouse(wheel);
    assert_ne!(app.chat.scroll_position(), chat);
    let chat = app.chat.scroll_position();

    wheel.column = 4;
    wheel.kind = MouseEventKind::ScrollDown;
    app.handle_mouse(wheel);
    draw(&mut app, &mut terminal);
    assert_eq!(app.chat.scroll_position(), chat);
    assert_eq!(visible_hit(&app, "row-02", RowAction::Open).unwrap().1, 3);
    assert!(frame_text(terminal.backend().buffer()).contains("4–8/21"));
    let pressed = visible_hit(&app, "row-03", RowAction::Open).unwrap();
    app.handle_mouse(press(pressed));
    let mut reordered = sessions;
    reordered[19].status = "waiting".into();
    reordered[4].status = "waiting".into();
    reordered.swap_remove(3);
    refresh(&mut app, reordered);
    draw(&mut app, &mut terminal);
    assert_eq!(visible_hit(&app, "row-02", RowAction::Open).unwrap().1, 3);
    assert_eq!(app.handle_mouse(release(pressed)), MouseOutcome::Ignored);
    assert!(app.drain_intents().is_empty());

    let at = visible_hit(&app, "row-02", RowAction::Open).unwrap();
    app.handle_mouse(press(at));
    app.handle_mouse(drag((at.0 + 3, at.1)));
    assert_eq!(app.handle_mouse(release(at)), MouseOutcome::Ignored);
    app.set_connected(false);
    assert_eq!(click(&mut app, at), MouseOutcome::Ignored);
    assert!(app.drain_intents().is_empty());
}

const SIDEBAR_IDS: [&str; 8] = [
    "session-A",
    "session-B",
    "session-C",
    "session-D",
    "session-E",
    "session-F",
    "session-G",
    "session-H",
];

fn sidebar_draft(side: SidebarSide) -> App {
    let mut config = AppConfig::default();
    config.layout.session_sidebar.default_open = true;
    config.layout.session_sidebar.side = side;
    let mut app = App::with_images(None, config, None, Images::disabled());
    app.set_connected(true);
    app.clear_welcome();
    app.input.set_text("keep this draft");
    app
}

fn grouped_sessions(boundaries: u8) -> Vec<SessionInfo> {
    let today = Local::now().date_naive();
    let mut group = 0;
    SIDEBAR_IDS
        .iter()
        .enumerate()
        .map(|(index, id)| {
            if index > 0 && boundaries & (1 << (index - 1)) != 0 {
                group += 1;
            }
            let date = today - Days::new([0, 1, 2, 20][group]);
            row(id, None, "idle", &format!("{date}T12:00:{:02}", 59 - index))
        })
        .collect()
}

fn sidebar_wheel(app: &mut App, down: bool) -> MouseOutcome {
    let area = app.session_sidebar.frame.area;
    let mut event = if down { wheel_down() } else { wheel_up() };
    event.column = area.x + 5;
    event.row = area.y + 2;
    app.handle_mouse(event)
}

fn draw_sidebar_page(app: &mut App, terminal: &mut Terminal<TestBackend>) -> Vec<String> {
    draw(app, terminal);
    let frame = &app.session_sidebar.frame;
    let column = frame.area.x + 5;
    let mut ids = Vec::new();
    for y in frame.area.y..frame.area.bottom() {
        if let Some((id, RowAction::Open)) = frame.hit(Position::new(column, y))
            && ids.last().is_none_or(|previous| previous != id)
        {
            ids.push(id.to_owned());
        }
    }
    let text = frame_text(terminal.backend().buffer());
    for id in &ids {
        assert!(
            text.contains(id),
            "hit for {id} lacked a visible title: {text}"
        );
    }
    ids
}

#[test]
fn sidebar_wheel_covers_320_grouped_layouts_in_each_direction() {
    for height in [8, 9, 10, 11, 14] {
        for boundaries in (0_u8..128).filter(|mask| mask.count_ones() <= 3) {
            let context = format!("height={height}, boundaries={boundaries:07b}");
            let mut app = sidebar_draft(SidebarSide::Left);
            let mut terminal = test_terminal(104, height);
            feed(&mut app, grouped_sessions(boundaries));
            let mut page = draw_sidebar_page(&mut app, &mut terminal);
            for down in [true, false] {
                let mut seen = [false; SIDEBAR_IDS.len()];
                for _ in 0..SIDEBAR_IDS.len() {
                    let first = SIDEBAR_IDS.iter().position(|id| *id == page[0]).unwrap();
                    let end = first + page.len();
                    assert_eq!(page, SIDEBAR_IDS[first..end], "{context}");
                    assert!(
                        frame_text(terminal.backend().buffer()).contains(&format!(
                            "{}–{end}/{}",
                            first + 1,
                            SIDEBAR_IDS.len()
                        )),
                        "{context}"
                    );
                    seen[first..end].fill(true);
                    let at_edge = if down {
                        end == SIDEBAR_IDS.len()
                    } else {
                        first == 0
                    };
                    let outcome = sidebar_wheel(&mut app, down);
                    let next = draw_sidebar_page(&mut app, &mut terminal);
                    if at_edge {
                        assert_eq!(outcome, MouseOutcome::Ignored, "{context}");
                        assert_eq!(next, page, "{context}");
                        break;
                    }
                    assert_eq!(outcome, MouseOutcome::Immediate, "{context}");
                    let next_first = SIDEBAR_IDS.iter().position(|id| *id == next[0]).unwrap();
                    let step = if down {
                        next_first.saturating_sub(first)
                    } else {
                        first.saturating_sub(next_first)
                    };
                    assert!(
                        (1..=3).contains(&step),
                        "{context}, down={down}, {page:?} → {next:?}"
                    );
                    page = next;
                }
                assert_eq!(seen, [true; SIDEBAR_IDS.len()], "{context}, down={down}");
            }
            assert!(app.drain_intents().is_empty());
        }
    }
}

#[test]
fn sidebar_wheel_makes_skipped_sessions_clickable_on_both_sides() {
    for side in [SidebarSide::Left, SidebarSide::Right] {
        for (target, second_line, scrolls) in [("session-C", 0, 1), ("session-F", 1, 2)] {
            let mut app = sidebar_draft(side);
            app.chat
                .push(ChatCell::AssistantMessage("history\n".repeat(80)));
            let mut terminal = test_terminal(104, 8);
            feed(&mut app, grouped_sessions(0));
            assert_eq!(draw_sidebar_page(&mut app, &mut terminal), SIDEBAR_IDS[..2]);
            let chat = app.chat.scroll_position();
            for _ in 0..scrolls {
                assert_eq!(sidebar_wheel(&mut app, true), MouseOutcome::Immediate);
                draw(&mut app, &mut terminal);
            }
            assert_eq!(app.chat.scroll_position(), chat);
            assert_eq!(app.input.text(), "keep this draft");
            assert!(app.session_id().is_none());
            assert!(app.drain_intents().is_empty());
            let frame = &app.session_sidebar.frame;
            let group_label = (frame.area.x + 5, frame.area.y + 1);
            assert_eq!(frame.hit(Position::new(group_label.0, group_label.1)), None);
            assert_eq!(click(&mut app, group_label), MouseOutcome::Ignored);
            let (x, y) = visible_hit(&app, target, RowAction::Open).unwrap();
            assert_eq!(
                click(&mut app, (x, y + second_line)),
                MouseOutcome::Immediate
            );
            assert!(matches!(app.drain_intents().as_slice(),
                [AppIntent::ResumeSession { session_id }] if session_id == target));
        }
    }
}

#[test]
fn sidebar_wheel_uses_the_new_offset_before_the_next_frame() {
    let mut app = sidebar_draft(SidebarSide::Right);
    let mut terminal = test_terminal(104, 9);
    feed(&mut app, grouped_sessions(0b10));
    assert_eq!(draw_sidebar_page(&mut app, &mut terminal), SIDEBAR_IDS[..2]);
    for _ in 0..2 {
        assert_eq!(sidebar_wheel(&mut app, true), MouseOutcome::Immediate);
    }
    assert_eq!(draw_sidebar_page(&mut app, &mut terminal), SIDEBAR_IDS[5..]);
    for _ in 0..2 {
        assert_eq!(sidebar_wheel(&mut app, false), MouseOutcome::Immediate);
    }
    assert_eq!(draw_sidebar_page(&mut app, &mut terminal), SIDEBAR_IDS[..2]);
}

#[test]
fn sidebar_wheel_handles_short_lists_expanded_rows_and_resize() {
    let mut app = sidebar_draft(SidebarSide::Left);
    let mut short = test_terminal(104, 8);
    assert!(draw_sidebar_page(&mut app, &mut short).is_empty());
    for down in [true, false] {
        assert_eq!(sidebar_wheel(&mut app, down), MouseOutcome::Ignored);
    }
    let mut sessions = grouped_sessions(0);
    feed(&mut app, sessions[..1].to_vec());
    assert_eq!(draw_sidebar_page(&mut app, &mut short), SIDEBAR_IDS[..1]);
    for down in [true, false] {
        assert_eq!(sidebar_wheel(&mut app, down), MouseOutcome::Ignored);
    }

    sessions[2].parent_session_id = Some(SIDEBAR_IDS[1].into());
    feed(&mut app, sessions);
    assert_eq!(draw_sidebar_page(&mut app, &mut short), SIDEBAR_IDS[..2]);
    let disclosure = visible_hit(&app, SIDEBAR_IDS[1], RowAction::ToggleChildren).unwrap();
    assert_eq!(click(&mut app, disclosure), MouseOutcome::Immediate);
    draw(&mut app, &mut short);
    for start in [2, 4, 6] {
        assert_eq!(sidebar_wheel(&mut app, true), MouseOutcome::Immediate);
        assert_eq!(
            draw_sidebar_page(&mut app, &mut short),
            SIDEBAR_IDS[start..start + 2]
        );
    }
    let mut tall = test_terminal(104, 14);
    assert_eq!(draw_sidebar_page(&mut app, &mut tall), SIDEBAR_IDS[3..]);
    assert_eq!(sidebar_wheel(&mut app, false), MouseOutcome::Immediate);
    assert_eq!(draw_sidebar_page(&mut app, &mut tall), SIDEBAR_IDS[..5]);
    let mut hidden = test_terminal(104, 7);
    assert!(draw_sidebar_page(&mut app, &mut hidden).is_empty());
    assert!(app.session_sidebar.frame.area.is_empty());
    assert_eq!(draw_sidebar_page(&mut app, &mut short), SIDEBAR_IDS[..2]);
}

#[test]
fn a_sidebar_switch_closes_the_old_picker_and_keeps_the_draft() {
    let mut app = app_with_message();
    let mut terminal = test_terminal(104, 22);
    draw(&mut app, &mut terminal);
    app.toggle_session_sidebar();
    refresh(&mut app, vec![row("Other", None, "idle", "")]);
    open_session_popup(&mut app, 3);
    app.drain_intents();
    draw(&mut app, &mut terminal);
    assert!(app.popup.height() > 0);
    let target = visible_hit(&app, "Other", RowAction::Open).unwrap();
    click(&mut app, target);
    assert!(
        matches!(app.drain_intents().as_slice(), [AppIntent::ResumeSession { session_id }] if session_id == "Other")
    );
    app.await_session_snapshot("Other".into());
    let mut event = sync_event(vec![], None, vec![], vec![], None);
    if let WingEvent::SyncSession(snapshot) = &mut event {
        snapshot.session_id = "Other".into();
    }
    app.handle_event(event);
    assert_eq!(app.popup.height(), 0);
    assert_eq!(app.input.text(), "/ss");
}

#[test]
fn the_current_row_shows_the_list_status_and_live_asks() {
    let mut app = app_with_message();
    let mut terminal = test_terminal(104, 22);
    draw(&mut app, &mut terminal);
    app.toggle_session_sidebar();
    app.await_session_snapshot("test-session".into());

    feed(&mut app, vec![row("test-session", None, "working", "")]);
    draw(&mut app, &mut terminal);
    let (x, y) = visible_hit(&app, "test-session", RowAction::Open).unwrap();
    assert_eq!(
        terminal.backend().buffer()[(x + 3, y)].fg,
        app.palette().warning
    );

    app.handle_event(sync_event(vec![], None, vec![], vec![], None));
    app.register_ask_panel(single_choice_panel("ask", &["yes", "no"]));
    draw(&mut app, &mut terminal);
    let (x, y) = visible_hit(&app, "test-session", RowAction::Open).unwrap();
    assert_eq!(terminal.backend().buffer()[(x + 3, y)].symbol(), "?");
}

#[test]
fn divider_drag_previews_then_saves_a_bounded_width_on_each_side() {
    for side in [SidebarSide::Left, SidebarSide::Right] {
        let mut app = app_with_message();
        let mut terminal = test_terminal(140, 20);
        app.config.layout.session_sidebar.side = side;
        draw(&mut app, &mut terminal);
        app.toggle_session_sidebar();
        draw(&mut app, &mut terminal);
        let frame = &app.session_sidebar.frame;
        let divider = (frame.divider.x, frame.divider.y + 2);
        let wider = if side == SidebarSide::Left { 25 } else { -25 };
        let destination = (divider.0.saturating_add_signed(wider), divider.1);
        assert_eq!(click(&mut app, divider), MouseOutcome::Immediate);
        assert!(app.drain_intents().is_empty());
        app.handle_mouse(press(divider));
        assert_eq!(app.handle_mouse(drag(destination)), MouseOutcome::Coalesced);
        assert!(!app.selection.is_press_active());
        assert!(app.drain_intents().is_empty());
        draw(&mut app, &mut terminal);
        assert_eq!(app.session_sidebar.frame.area.width, 40);
        assert_eq!(app.config.layout.session_sidebar.width, 24);
        app.config_snapshot = Some(app.config.clone());
        assert_eq!(
            app.handle_mouse(release(destination)),
            MouseOutcome::Immediate
        );
        assert!(matches!(
            app.drain_intents().as_slice(),
            [AppIntent::SaveSidebarWidth { width: 40 }]
        ));
        assert_eq!(app.config.layout.session_sidebar.width, 40);
        assert_eq!(
            app.config_snapshot
                .as_ref()
                .unwrap()
                .layout
                .session_sidebar
                .width,
            40
        );

        let mut narrow = test_terminal(87, 20);
        draw(&mut app, &mut narrow);
        assert_eq!(app.session_sidebar.frame.area.width, 23);
        assert_eq!(app.geometry.chat_band().width, 64);
        let divider = app.session_sidebar.frame.divider;
        click(&mut app, (divider.x, divider.y));
        assert!(app.drain_intents().is_empty());
        let narrower = if side == SidebarSide::Left { -1 } else { 1 };
        let at = (divider.x.saturating_add_signed(narrower), divider.y + 1);
        app.handle_mouse(press((divider.x, divider.y + 1)));
        app.handle_mouse(drag(at));
        app.handle_mouse(release(at));
        assert!(matches!(
            app.drain_intents().as_slice(),
            [AppIntent::SaveSidebarWidth { width: 22 }]
        ));
        app.config.layout.session_sidebar.width = 40;
        draw(&mut app, &mut terminal);
        assert_eq!(app.session_sidebar.frame.area.width, 40);
        let divider = app.session_sidebar.frame.divider;
        let smaller = (divider.x.saturating_add_signed(-wider), divider.y + 1);
        app.handle_mouse(press((divider.x, divider.y + 1)));
        app.handle_mouse(drag(smaller));
        draw(&mut app, &mut terminal);
        assert_eq!(app.session_sidebar.frame.area.width, 20);
        app.toggle_session_sidebar();
        app.handle_mouse(release(smaller));
        assert!(app.drain_intents().is_empty());
        assert_eq!(app.config.layout.session_sidebar.width, 40);
    }
}

#[test]
fn time_groups_keep_trees_together_and_reveal_the_active_descendant() {
    let mut config = AppConfig::default();
    config.layout.session_sidebar.default_open = true;
    let mut app = App::new("test-session".into(), config, None);
    app.clear_welcome();
    let mut terminal = test_terminal(120, 38);
    let today = chrono::Local::now().date_naive();
    let ago = |days| format!("{}T12:00:00", today - chrono::Days::new(days));
    let sessions = vec![
        row("Root", None, "idle", &ago(12)),
        row("Child", Some("Root"), "working", &ago(0)),
        row("Grandchild", Some("Child"), "waiting", &ago(2)),
        row("Yesterday", None, "idle", &ago(1)),
        row("Week boundary", None, "idle", &ago(7)),
        row("Eight days", None, "idle", &ago(8)),
        row("Missing", None, "idle", "unknown"),
    ];
    refresh(&mut app, sessions.clone());
    draw(&mut app, &mut terminal);
    let screen = frame_text(terminal.backend().buffer());
    let headings = ["最 近", "昨 天", "一 周", "更 久"].map(|label| {
        screen
            .find(label)
            .unwrap_or_else(|| panic!("missing {label}:\n{screen}"))
    });
    assert!(headings.windows(2).all(|orders| orders[0] < orders[1]));
    for (label, group) in [
        ("Root", 0),
        ("Yesterday", 1),
        ("Week boundary", 2),
        ("Eight days", 3),
        ("Missing", 3),
    ] {
        let index = screen
            .find(label)
            .unwrap_or_else(|| panic!("missing {label}:\n{screen}"));
        assert!(index > headings[group]);
        assert!(headings.get(group + 1).is_none_or(|end| index < *end));
    }
    assert!(visible_hit(&app, "Child", RowAction::Open).is_none());
    assert!(visible_hit(&app, "Grandchild", RowAction::Open).is_none());
    let (x, y) = visible_hit(&app, "Root", RowAction::Open).unwrap();
    assert_eq!(app.session_sidebar.frame.hit(Position::new(x, y - 1)), None);

    let disclosure = visible_hit(&app, "Root", RowAction::ToggleChildren).unwrap();
    click(&mut app, disclosure);
    draw(&mut app, &mut terminal);
    assert!(visible_hit(&app, "Child", RowAction::Open).is_some());
    assert!(visible_hit(&app, "Grandchild", RowAction::Open).is_none());

    app.await_session_snapshot("Grandchild".into());
    let mut event = sync_event(vec![], None, vec![], vec![], None);
    if let WingEvent::SyncSession(snapshot) = &mut event {
        snapshot.session_id = "Grandchild".into();
    }
    app.handle_event(event);
    draw(&mut app, &mut terminal);
    let grandchild = visible_hit(&app, "Grandchild", RowAction::Open).unwrap();
    assert_eq!(
        terminal.backend().buffer()[grandchild].bg,
        app.palette().surface
    );

    let disclosure = visible_hit(&app, "Root", RowAction::ToggleChildren).unwrap();
    click(&mut app, disclosure);
    let mut updated = sessions;
    updated[1].status = "idle".into();
    refresh(&mut app, updated);
    draw(&mut app, &mut terminal);
    assert!(visible_hit(&app, "Grandchild", RowAction::Open).is_none());
}

#[test]
fn a_failed_width_save_reports_the_error_and_retains_the_live_width() {
    let mut app = app_with_message();
    app.config.layout.session_sidebar.width = 31;
    app.finish_sidebar_width_save(Err(crate::config::store::StoreError::Conflict {
        path: "config.yaml".into(),
    }));
    assert!(
        app.toast
            .as_ref()
            .unwrap()
            .message
            .contains("侧栏宽度保存失败")
    );
    assert_eq!(app.config.layout.session_sidebar.width, 31);
}

fn watched_row(id: &str, status: &str, sort_time: f64) -> wing_api_client::models::SessionListRow {
    wing_api_client::models::SessionListRow {
        info: row(id, None, status, "2026-11-30T12:00:00"),
        sort_time,
    }
}

#[test]
fn sidebar_watch_commits_early_deltas_and_shares_its_rows_with_picker() {
    use ratatui::layout::Rect;
    use wing_api_client::models::{SessionListDelta, SessionListSnapshot};

    let mut app = test_app();
    app.session_sidebar.frame.area = Rect::new(0, 0, 24, 12);
    assert_eq!(app.session_sidebar.watch_action(true), Some(1));
    let delta = SessionListDelta {
        generation: 1,
        seq: 1,
        upsert: vec![watched_row("waiting", "waiting", 2.0)],
        remove: vec!["archived".into()],
        archive_changed: Some(true),
    };
    app.handle_event(WingEvent::SessionListChanged(delta.clone()));
    assert!(!app.apply_watched_session_picker());
    app.session_sidebar.finish_watch(
        1,
        Ok(SessionListSnapshot {
            generation: 1,
            seq: 0,
            sessions: vec![
                watched_row("archived", "idle", 3.0),
                watched_row("cold", "inactive", 4.0),
            ],
        }),
    );
    app.apply_watched_session_picker();
    assert!(app.session_sidebar.watch_deadline(true).is_none());
    assert!(
        app.popup
            .cache
            .sessions
            .iter()
            .any(|row| row.id == "waiting")
    );
    assert!(
        app.popup
            .cache
            .sessions
            .iter()
            .all(|row| row.id != "archived")
    );
    app.handle_event(WingEvent::SessionListChanged(delta.clone()));
    assert!(app.session_sidebar.watch_deadline(true).is_none());
    app.handle_event(WingEvent::SessionListChanged(SessionListDelta {
        seq: 2,
        upsert: vec![watched_row("waiting", "inactive", 2.0)],
        remove: Vec::new(),
        ..delta.clone()
    }));
    assert!(app.apply_watched_session_picker());
    let waiting = app
        .popup
        .cache
        .sessions
        .iter()
        .find(|row| row.id == "waiting")
        .unwrap();
    assert_eq!(waiting.status, "inactive");
    app.handle_event(WingEvent::SessionListChanged(SessionListDelta {
        seq: 3,
        upsert: vec![watched_row("future", "compacting", 5.0)],
        remove: Vec::new(),
        ..delta.clone()
    }));
    assert!(app.apply_watched_session_picker());
    assert!(
        app.popup
            .cache
            .sessions
            .iter()
            .any(|row| row.id == "future" && row.parsed_status().is_none())
    );
    app.handle_event(WingEvent::SessionListChanged(SessionListDelta {
        seq: 5,
        ..delta
    }));
    assert!(app.session_sidebar.watch_deadline(true).unwrap() > Instant::now());
    assert!(!app.apply_watched_session_picker());
    // 重连：新连接重新订阅（代号 +1）。
    app.session_sidebar.connection_changed(false);
    app.session_sidebar.connection_changed(true);
    assert_eq!(app.session_sidebar.watch_action(true), Some(2));
    app.handle_event(WingEvent::SessionListReset {
        generation: Some(1),
    });
    assert!(app.session_sidebar.watch_deadline(true).is_none());
    app.handle_event(WingEvent::SessionListReset {
        generation: Some(2),
    });
    assert!(app.session_sidebar.watch_deadline(true).unwrap() > Instant::now());
}

fn promote_second_session(app: &mut App) {
    app.handle_event(WingEvent::SessionListChanged(SessionListDelta {
        generation: 1,
        seq: 1,
        upsert: vec![SessionListRow {
            info: row("second", None, "waiting", "2026-11-30T12:02:00"),
            sort_time: 2.0,
        }],
        remove: Vec::new(),
        archive_changed: None,
    }));
}

#[test]
fn sidebar_and_session_picker_see_the_latest_rows_in_either_read_order() {
    for (command, picker_first) in [
        ("/ss", false),
        ("/ss", true),
        ("/session", false),
        ("/session", true),
    ] {
        let mut app = test_app();
        app.reset_to_draft();
        feed(
            &mut app,
            vec![
                row("first", None, "idle", "2026-11-30T12:01:00"),
                row("second", None, "idle", "2026-11-30T12:00:00"),
            ],
        );
        promote_second_session(&mut app);
        let mut terminal = test_terminal(104, 24);
        draw(&mut app, &mut terminal);
        assert!(app.session_sidebar.frame.area.is_empty());

        let open_picker = |app: &mut App| {
            app.input.set_text(command);
            app.update_popup_from_input();
            assert_eq!(app.popup.active.session_panel_command(), Some(command));
            assert!(app.popup.cache.sessions_fetched);
            let rows = &app.popup.cache.sessions;
            assert_eq!(
                rows.iter().map(|row| row.id.as_str()).collect::<Vec<_>>(),
                ["second", "first"]
            );
            assert_eq!(rows[0].status, "waiting");
        };
        if picker_first {
            open_picker(&mut app);
        }
        app.toggle_session_sidebar();
        for _ in 0..2 {
            draw(&mut app, &mut terminal);
            let (x, y) = visible_hit(&app, "second", RowAction::Open).unwrap();
            assert!(y < visible_hit(&app, "first", RowAction::Open).unwrap().1);
            assert_eq!(terminal.backend().buffer()[(x + 3, y)].symbol(), "?");
        }
        if !picker_first {
            open_picker(&mut app);
        }
        app.input.clear();
        app.update_popup_from_input();
        open_picker(&mut app);
    }
}

#[test]
fn a_watch_delta_leaves_the_open_ss_rows_and_selection_in_place() {
    let mut app = test_app();
    feed(
        &mut app,
        vec![
            row("first", None, "idle", "2026-11-30T12:01:00"),
            row("second", None, "idle", "2026-11-30T12:00:00"),
        ],
    );
    app.input.set_text("/ss");
    app.update_popup_from_input();
    app.handle_key(key(KeyCode::Down));
    assert_eq!(app.popup.active.selected_name(), Some("second"));

    promote_second_session(&mut app);
    assert_eq!(app.popup.active.selected_name(), Some("second"));
    assert_eq!(app.popup.cache.sessions[0].id, "first");
    assert_eq!(app.popup.cache.sessions[1].status, "idle");

    app.input.clear();
    app.update_popup_from_input();
    app.input.set_text("/ss");
    app.update_popup_from_input();
    assert_eq!(app.popup.cache.sessions[0].id, "second");
    assert_eq!(app.popup.cache.sessions[0].status, "waiting");
}

#[test]
fn sidebar_watch_discards_invalid_baselines_and_frames_and_fences_disconnect() {
    use ratatui::layout::Rect;
    use wing_api_client::models::{SessionListDelta, SessionListSnapshot};

    let mut app = test_app();
    app.session_sidebar.frame.area = Rect::new(0, 0, 24, 12);
    for (index, result) in [
        Err("cannot fetch baseline".into()),
        Ok(SessionListSnapshot {
            generation: 2,
            seq: 0,
            sessions: vec![watched_row("", "idle", 3.0)],
        }),
        Ok(SessionListSnapshot {
            generation: 3,
            seq: 0,
            sessions: Vec::new(),
        }),
    ]
    .into_iter()
    .enumerate()
    {
        let generation = (index + 1) as u64;
        assert_eq!(app.session_sidebar.watch_action(true), Some(generation));
        if index == 2 {
            for seq in 1..=129 {
                app.handle_event(WingEvent::SessionListChanged(SessionListDelta {
                    generation,
                    seq,
                    upsert: Vec::new(),
                    remove: Vec::new(),
                    archive_changed: None,
                }));
            }
        }
        app.session_sidebar.finish_watch(generation, result);
        assert!(!app.apply_watched_session_picker());
        assert!(app.session_sidebar.watch_action(true).is_none());
        app.set_connected(false);
        assert!(app.session_sidebar.watch_deadline(false).is_none());
        app.set_connected(true);
    }
}

#[test]
fn a_failing_watch_is_visible_in_the_ss_panel_and_recovery_fills_it_without_a_keystroke() {
    use wing_api_client::models::SessionListSnapshot;

    let mut app = test_app();
    // 订阅起来，首帧失败（如列表解码失败）→ 退避重试。
    assert_eq!(app.session_sidebar.watch_action(true), Some(1));
    app.session_sidebar
        .finish_watch(1, Err("decode failed".into()));
    assert!(app.session_sidebar.watch_failing());

    // 打开 /ss：占位给「更新失败」的可见状态，而不是无声的命令占位。
    app.input.set_text("/ss");
    app.update_popup_from_input();
    assert_eq!(app.popup.active.session_panel_command(), Some("/ss"));
    let (_, _, _, header) = app.popup.active.render_data().expect("panel is open");
    assert_eq!(
        header.unwrap().title.as_deref(),
        Some("会话列表更新失败，重试中…")
    );
    assert!(!app.popup.cache.sessions_fetched);

    // 重连后新订阅产出首帧：回执路径据面板身份自动填行，占位无需下一次按键
    // 即升级成真实面板（失败可见，恢复也可见）。
    app.set_connected(false);
    app.set_connected(true);
    assert_eq!(app.session_sidebar.watch_action(true), Some(2));
    app.handle_fetch_result(crate::app::intent::FetchResult {
        session_id: "test-session".into(),
        payload: crate::app::intent::FetchPayload::SessionListWatch {
            generation: 2,
            result: Ok(SessionListSnapshot {
                generation: 2,
                seq: 0,
                sessions: vec![watched_row("recovered", "idle", 1.0)],
            }),
        },
    });
    assert!(app.popup.cache.sessions_fetched);
    assert!(
        !app.session_sidebar.watch_failing(),
        "快照成功清零失败计数（归零路径钉住）"
    );
    assert!(
        app.popup
            .cache
            .sessions
            .iter()
            .any(|row| row.id == "recovered")
    );
    let (_, _, _, header) = app.popup.active.render_data().expect("panel is open");
    assert_eq!(header.unwrap().title, None, "根层不占标题行");
}

#[test]
fn an_open_ss_panel_updates_its_status_when_the_watch_fails() {
    let mut app = test_app();
    assert_eq!(app.session_sidebar.watch_action(true), Some(1));
    // 面板先打开：订阅还没产出首帧 → 「加载中」。
    app.input.set_text("/ss");
    app.update_popup_from_input();
    let (_, _, _, header) = app.popup.active.render_data().expect("panel is open");
    assert_eq!(header.unwrap().title.as_deref(), Some("会话列表加载中…"));

    // 首帧失败的回执到达：面板原地升级为「更新失败」，无需下一次按键。
    app.handle_fetch_result(crate::app::intent::FetchResult {
        session_id: "test-session".into(),
        payload: crate::app::intent::FetchPayload::SessionListWatch {
            generation: 1,
            result: Err("decode failed".into()),
        },
    });
    let (_, _, _, header) = app.popup.active.render_data().expect("panel is open");
    assert_eq!(
        header.unwrap().title.as_deref(),
        Some("会话列表更新失败，重试中…")
    );
}

#[test]
fn an_offline_watch_shows_the_offline_status_not_a_lie() {
    // 断连清掉相位但不清失败计数：离线期间没有订阅在跑，占位给「离线」第三态——
    // 不得谎报「重试中」或「加载中」，也不得无声（标题行必须可见）。
    let mut app = test_app();
    assert_eq!(app.session_sidebar.watch_action(true), Some(1));
    app.session_sidebar
        .finish_watch(1, Err("decode failed".into()));
    app.input.set_text("/ss");
    app.update_popup_from_input();
    assert!(app.session_sidebar.watch_failing(), "在线且失败 → 重试中");

    app.set_connected(false);
    assert!(
        !app.session_sidebar.watch_failing(),
        "离线无重试在跑，watch_failing 必须为假"
    );
    app.update_popup_from_input();
    let (_, _, _, header) = app.popup.active.render_data().expect("panel is open");
    assert_eq!(
        header.unwrap().title.as_deref(),
        Some("离线，等待重连…"),
        "离线给第三态文案，占位可见且不谎报"
    );
}

#[test]
fn invalidating_the_cache_while_live_self_heals_on_the_next_keystroke() {
    // 回归钉住：占位算面板身份后，「订阅仍 Live 但行集被 /rename 等回执失效」
    // 必须能靠下一次按键补回行集（base 版能力），而不是永久停在「加载中…」占位。
    let mut app = test_app();
    feed(
        &mut app,
        vec![row("s1", None, "idle", "2026-11-30T12:00:00")],
    );
    app.input.set_text("/ss");
    app.update_popup_from_input();
    assert!(app.popup.cache.sessions_fetched, "前提：面板已有行集");
    assert!(app.popup.cache.sessions.iter().any(|r| r.id == "s1"));

    // /rename / /workdir 回执失效行集，但订阅相位保持 Live（无重订）。
    app.invalidate_session_cache();
    assert!(!app.popup.cache.sessions_fetched);
    assert!(
        app.session_sidebar.watch_deadline(true).is_none(),
        "前提：订阅仍 Live，没有重试在途"
    );

    // 一次按键 → 行集补回（自愈），不停在占位。
    app.update_popup_from_input();
    assert!(app.popup.cache.sessions_fetched, "按键自愈：行集补回");
    assert!(app.popup.cache.sessions.iter().any(|r| r.id == "s1"));
    let (rows, _, _, header) = app.popup.active.render_data().expect("panel is open");
    assert!(!rows.is_empty(), "画的是真实行集");
    assert_eq!(header.unwrap().title, None, "不是状态占位");
}

#[test]
fn invalidating_the_cache_while_live_self_heals_on_the_next_push() {
    // 同上，但走推送路径：失效后的一次 SessionListChanged 应填回行集而非画占位。
    use wing_api_client::models::SessionListDelta;

    let mut app = test_app();
    feed(
        &mut app,
        vec![row("s1", None, "idle", "2026-11-30T12:00:00")],
    );
    app.input.set_text("/ss");
    app.update_popup_from_input();
    assert!(app.popup.cache.sessions_fetched);
    app.invalidate_session_cache();
    assert!(!app.popup.cache.sessions_fetched);

    app.handle_event(WingEvent::SessionListChanged(SessionListDelta {
        generation: 1,
        seq: 1,
        upsert: vec![watched_row("s1", "idle", 1.0)],
        remove: Vec::new(),
        archive_changed: None,
    }));
    assert!(app.popup.cache.sessions_fetched, "推送自愈：行集补回");
    assert!(app.popup.cache.sessions.iter().any(|r| r.id == "s1"));
}

#[test]
fn returning_to_a_draft_removes_only_the_synthetic_current_sidebar_row() {
    let mut app = test_app();
    let mut terminal = test_terminal(104, 24);
    feed(
        &mut app,
        vec![row("another-session", None, "idle", "2026-01-01T00:00:00")],
    );
    draw(&mut app, &mut terminal);
    app.toggle_session_sidebar();
    draw(&mut app, &mut terminal);
    assert!(visible_hit(&app, "test-session", RowAction::Open).is_some());
    assert!(visible_hit(&app, "another-session", RowAction::Open).is_some());

    app.reset_to_draft();
    draw(&mut app, &mut terminal);
    assert!(app.session_id().is_none());
    assert!(visible_hit(&app, "test-session", RowAction::Open).is_none());
    assert!(visible_hit(&app, "another-session", RowAction::Open).is_some());
}

#[test]
fn watch_failure_is_visible_with_the_sidebar_closed_until_recovery() {
    let mut app = test_app();
    let mut terminal = test_terminal(100, 24);
    assert_eq!(app.session_sidebar.watch_action(true), Some(1));
    app.session_sidebar
        .finish_watch(1, Err("unavailable".into()));
    draw(&mut app, &mut terminal);
    assert!(app.session_sidebar.frame.area.is_empty());
    assert!(
        frame_text(terminal.backend().buffer())
            .replace(' ', "")
            .contains("会话列表更新失败")
    );
    feed(
        &mut app,
        vec![row("cached", None, "idle", "2026-11-30T12:00:00")],
    );
    draw(&mut app, &mut terminal);
    assert!(
        !frame_text(terminal.backend().buffer())
            .replace(' ', "")
            .contains("会话列表更新失败")
    );
    app.input.set_text("/ss");
    app.update_popup_from_input();
    app.session_sidebar.reset_watch(Some(2));
    draw(&mut app, &mut terminal);
    assert!(
        frame_text(terminal.backend().buffer())
            .replace(' ', "")
            .contains("会话列表更新失败")
    );
}
