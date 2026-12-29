use super::*;
use crate::app::runner::recover_subscription;

#[test]
fn branch_picker_refreshes_when_history_changes() {
    for change in [
        user_input_event(
            "compact_done",
            json!({"original_tokens": 99, "compressed_tokens": 10}),
        ),
        user_input_event(
            "session_history_refreshed",
            json!({"status":"idle", "messages":[],"pending_user_messages":[]}),
        ),
        user_input_snapshot(json!([]), json!([])),
    ] {
        let mut app = test_app();
        app.input.set_text("/fork ");
        app.handle_event(user_input_event(
            "branch_targets",
            json!({"targets":[{"uuid":"old", "content":"prior"}]}),
        ));
        assert_eq!(app.popup.active.selected_name(), Some("old"));
        app.drain_intents();
        app.handle_event(change);
        assert!(app.popup.cache.branches.is_empty());
        assert_ne!(app.popup.active.selected_name(), Some("old"));
        assert!(
            app.drain_intents()
                .iter()
                .any(|intent| matches!(intent, AppIntent::FetchBranches))
        );
    }
}

#[test]
fn branch_picker_drops_late_http_and_surfaces_current_errors() {
    let mut app = test_app();
    let reply = |generation, result| FetchResult {
        session_id: "test-session".into(),
        payload: FetchPayload::Branches { generation, result },
    };
    let old = app.popup.branch_generation;
    app.handle_event(user_input_event(
        "branch_targets",
        json!({"targets":[{"uuid":"current", "content":"(current)"}]}),
    ));
    app.handle_fetch_result(reply(
        old,
        Ok(
            serde_json::from_value(json!({"targets":[{"uuid":"expired", "content":"old"}]}))
                .unwrap(),
        ),
    ));
    assert_eq!(
        app.popup.cache.branches,
        [("current".into(), "(current)".into())]
    );
    app.handle_fetch_result(reply(
        app.popup.branch_generation,
        Err("branches unavailable".into()),
    ));
    assert_eq!(app.toast.as_ref().unwrap().message, "branches unavailable");
    app.reset_to_draft();
    assert!(app.popup.cache.branches.is_empty());
}

const BRANCHES: &str = "/api/session/branches?session_id=test-session";
const REWIND: &str = "/api/session/rewind";
const FORK: &str = "/api/session/fork";
const FRESH: &str = r#"{"targets":[{"uuid":"summary","content":"new summary"},{"uuid":"current","content":"(current)"}]}"#;

fn open_picker(app: &mut crate::app::App, command: &str) {
    app.handle_event(user_input_event(
        "branch_targets",
        json!({"targets":[{"uuid":"before","content":"prior"},{"uuid":"current","content":"(current)"}]}),
    ));
    app.input.set_text(command);
    app.handle_key(key(KeyCode::Char(' ')));
    assert_eq!(app.popup.active.selected_name(), Some("before"));
}

#[tokio::test]
async fn rewind_preserves_the_displayed_current_across_a_refresh() {
    let gateway = FakeGateway::start_with_replies(HashMap::from([
        (BRANCHES, (200, FRESH)),
        (REWIND, (200, r#"{"ok":true}"#)),
    ]))
    .await;
    let mut runner = Runner::connect(&gateway, test_app()).await;
    open_picker(&mut runner.app, "/rewind");
    runner.app.handle_key(key(KeyCode::Down));
    assert!(runner.redraw().await.contains("(current)"));
    assert_eq!(runner.app.popup.active.selected_name(), Some("current"));
    runner.app.handle_event(user_input_event(
        "compact_done",
        json!({"original_tokens":99,"compressed_tokens":10}),
    ));
    assert!(!runner.redraw().await.contains("prior"));
    runner.receive().await;
    // The fetch and Enter can both land before the next frame.
    runner.app.handle_key(key(KeyCode::Enter));
    runner.flush().await;
    assert_eq!(
        gateway.session_requests.lock().unwrap().last().unwrap(),
        &(
            REWIND.into(),
            json!({"session_id":"test-session","target_uuid":"current"})
        )
    );
}

#[tokio::test]
async fn new_or_replaced_targets_require_a_visible_selection() {
    for replace in [false, true] {
        let gateway = FakeGateway::start_with_replies(HashMap::from([
            (BRANCHES, (200, FRESH)),
            (REWIND, (200, r#"{"ok":true}"#)),
        ]))
        .await;
        let mut runner = Runner::connect(&gateway, test_app()).await;
        if replace {
            open_picker(&mut runner.app, "/rewind");
            assert!(runner.redraw().await.contains("prior"));
            runner.app.handle_event(user_input_event(
                "branch_targets",
                serde_json::from_str(FRESH).unwrap(),
            ));
        } else {
            runner.app.input.set_text("/rewind");
            runner.app.handle_key(key(KeyCode::Char(' ')));
            runner.flush().await;
            runner.receive().await;
        }
        runner.app.handle_key(key(KeyCode::Enter));
        runner.flush().await;
        assert!(
            !gateway
                .request_paths
                .lock()
                .unwrap()
                .iter()
                .any(|p| p == REWIND)
        );
        assert_eq!(runner.app.input.text(), "/rewind ");
        assert!(runner.redraw().await.contains("new summary"));
        runner.app.handle_key(key(KeyCode::Enter));
        runner.flush().await;
        assert_eq!(
            gateway.session_requests.lock().unwrap().last().unwrap(),
            &(
                REWIND.into(),
                json!({"session_id":"test-session","target_uuid":"summary"})
            )
        );
        assert!(runner.app.popup.cache.branches.is_empty());
    }
}

#[tokio::test]
async fn no_session_shows_the_start_hint_when_opening_a_branch_picker() {
    let gateway = FakeGateway::start().await;
    for command in ["/fork ", "/rewind "] {
        let mut runner = Runner::connect(&gateway, draft_app()).await;
        runner.app.handle_paste(command);
        runner.app.handle_key(key(KeyCode::Enter));
        let frame = runner.redraw().await;
        assert!(
            frame.contains("Send a message to start a session"),
            "{frame}"
        );
        assert_eq!(runner.app.input.text(), command);
    }
    assert!(gateway.request_paths.lock().unwrap().is_empty());
}

#[test]
fn compact_receipt_expires_only_its_session_before_the_websocket_event() {
    let mut app = test_app();
    open_picker(&mut app, "/fork");
    let compact = |sid: &str| FetchResult {
        session_id: sid.into(),
        payload: FetchPayload::CompactDone {
            original: 99,
            compressed: 10,
        },
    };
    app.handle_fetch_result(compact("other"));
    assert_eq!(app.popup.active.selected_name(), Some("before"));
    let generation = app.popup.branch_generation;
    app.handle_fetch_result(compact("test-session"));
    app.handle_fetch_result(FetchResult {
        session_id: "test-session".into(),
        payload: FetchPayload::Branches {
            generation,
            result: Ok(serde_json::from_str(FRESH).unwrap()),
        },
    });
    assert!(app.popup.cache.branches.is_empty());
    assert_ne!(app.popup.active.selected_name(), Some("before"));
    assert!(
        app.drain_intents()
            .iter()
            .any(|i| matches!(i, AppIntent::FetchBranches))
    );
}

#[test]
fn disconnect_clears_visible_rows_and_snapshot_timeout_refetches_them() {
    let mut app = test_app();
    open_picker(&mut app, "/rewind");
    app.note_connection_lost(None);
    assert!(app.popup.cache.branches.is_empty());
    assert_ne!(app.popup.active.selected_name(), Some("before"));
    assert!(
        !app.drain_intents()
            .iter()
            .any(|i| matches!(i, AppIntent::FetchBranches))
    );
    app.await_session_snapshot("test-session".into());
    app.set_connected(true);
    app.expire_session_snapshot(app.snapshot_deadline().unwrap());
    assert!(app.user_input_ready());
    assert!(app.history_incomplete);
    assert!(
        app.drain_intents()
            .iter()
            .any(|i| matches!(i, AppIntent::FetchBranches))
    );
}

#[tokio::test]
async fn live_only_recovery_rejects_the_old_connections_get() {
    use crate::gateway::CloseReason;
    let gateway = FakeGateway::start_with_replies(HashMap::from([
        (BRANCHES, (200, FRESH)),
        (
            "/api/session/resume",
            (200, r#"{"session_id":"test-session"}"#),
        ),
        ("/api/session/subscribe", (200, "{}")),
    ]))
    .await;
    let mut runner = Runner::connect(&gateway, test_app()).await;
    let release = gateway.pause(BRANCHES);
    runner.app.input.set_text("/fork");
    runner.app.handle_key(key(KeyCode::Char(' ')));
    runner.flush().await;
    gateway.wait_request(BRANCHES).await;
    runner.app.await_session_snapshot("test-session".into());
    runner
        .app
        .note_connection_lost(Some(&CloseReason::FrameTooLarge {
            size: 1024,
            max_size: 128,
        }));
    runner.transport = Some(connect(&gateway).await);
    recover_subscription(&mut runner.app, &mut runner.transport)
        .await
        .unwrap();
    assert!(runner.app.history_incomplete && runner.app.user_input_ready());
    release.notify_one();
    runner.receive().await;
    assert!(runner.app.popup.cache.branches.is_empty());
    assert_ne!(runner.app.popup.active.selected_name(), Some("summary"));
    runner.flush().await;
    release.notify_one();
    runner.receive().await;
    assert_eq!(runner.app.popup.active.selected_name(), Some("summary"));
}

async fn fork_from_picker(draft: &str, subscribe: bool) -> Runner {
    let response = json!({"session_id":"forked","draft":draft}).to_string();
    let gateway = FakeGateway::start_with_session_handler(move |path, request| match path {
        FORK => Some((200, response.clone())),
        "/api/session/subscribe" if !subscribe => {
            Some((503, r#"{"detail":"subscribe refused"}"#.into()))
        }
        _ => successful_draft_reply(path, request),
    })
    .await;
    let mut runner = Runner::connect(&gateway, test_app()).await;
    runner.app.handle_event(user_input_event(
        "branch_targets",
        serde_json::from_str(FRESH).unwrap(),
    ));
    runner.app.input.set_text("/fork");
    runner.app.handle_key(key(KeyCode::Char(' ')));
    let target = if draft.is_empty() {
        runner.app.handle_key(key(KeyCode::Down));
        "current"
    } else {
        "summary"
    };
    assert!(runner.redraw().await.contains("new summary"));
    runner.app.handle_key(key(KeyCode::Enter));
    runner.flush().await;
    assert_eq!(
        gateway.session_requests.lock().unwrap().first().unwrap(),
        &(
            FORK.into(),
            json!({"source_session_id":"test-session","target_uuid":target})
        )
    );
    assert_eq!(runner.app.session_id(), Some("test-session"));
    assert!(runner.app.input.is_empty());
    runner
}

#[tokio::test]
async fn fork_restores_the_full_http_draft_once_on_the_matching_snapshot() {
    let draft = format!("[Compact] {}\nsecond line", "内容 ".repeat(256));
    let mut runner = fork_from_picker(&draft, true).await;
    let app = &mut runner.app;
    app.handle_event(switch_snapshot("test-session"));
    assert!(app.input.is_empty());
    app.handle_event(switch_snapshot("forked"));
    assert_eq!(app.session_id(), Some("forked"));
    assert_eq!(app.input.text(), draft);
    app.input.clear();
    app.await_session_snapshot("forked".into());
    app.handle_event(switch_snapshot("forked"));
    assert!(app.input.is_empty());
}

#[tokio::test]
async fn fork_draft_survives_resubscription_and_preserves_new_text_and_images() {
    let mut runner = fork_from_picker("[Compact] summary", true).await;
    runner.app.handle_key(key(KeyCode::Char('n')));
    runner.app.input.insert_image(image(0x01, 10));
    runner.app.note_connection_lost(None);
    recover_subscription(&mut runner.app, &mut runner.transport)
        .await
        .unwrap();
    let app = &mut runner.app;
    app.expire_session_snapshot(app.snapshot_deadline().unwrap());
    assert_eq!(app.session_id(), Some("forked"));
    assert!(app.history_incomplete);
    app.handle_event(switch_snapshot("forked"));
    app.handle_key(key(KeyCode::Enter));
    assert!(app.drain_intents().iter().any(|intent| matches!(
        intent, AppIntent::SendMessage { content, images, .. }
        if content == "n\n[Compact] summary" && images == &[image(0x01, 10)]
    )));
}

#[tokio::test]
async fn failed_superseded_and_current_forks_leave_the_composer_alone() {
    let mut runner = fork_from_picker("failed", false).await;
    assert!(
        runner
            .app
            .toast
            .as_ref()
            .unwrap()
            .message
            .contains("subscribe refused")
    );
    runner.app.handle_paste("original");
    runner.app.handle_event(switch_snapshot("forked"));
    assert_eq!(runner.app.session_id(), Some("test-session"));
    assert_eq!(runner.app.input.text(), "original");
    let mut runner = fork_from_picker("superseded", true).await;
    runner.command("/session other").await;
    runner.app.handle_event(switch_snapshot("other"));
    assert_eq!(runner.app.session_id(), Some("other"));
    runner.app.handle_event(switch_snapshot("forked"));
    assert!(runner.app.input.is_empty());
    let mut runner = fork_from_picker("", true).await;
    runner.app.handle_paste("keep");
    runner.app.handle_event(switch_snapshot("forked"));
    assert_eq!(runner.app.input.text(), "keep");
}

#[test]
fn confirming_while_loading_keeps_the_anchor_but_editing_the_filter_reselects() {
    let mut app = test_app();
    open_picker(&mut app, "/fork");
    app.handle_key(key(KeyCode::Down));
    let mut terminal = test_terminal(100, 32);
    draw(&mut app, &mut terminal);
    app.handle_event(user_input_event(
        "compact_done",
        json!({"original_tokens":99,"compressed_tokens":10}),
    ));
    app.handle_key(key(KeyCode::Enter));
    assert!(
        app.drain_intents()
            .iter()
            .all(|i| matches!(i, AppIntent::FetchBranches))
    );
    for targets in [
        json!([{"uuid":"current","content":"(current)"}]),
        json!([{"uuid":"cur","content":"short"},{"uuid":"next","content":"new"},{"uuid":"current","content":"(current)"}]),
    ] {
        app.handle_event(user_input_event(
            "branch_targets",
            json!({"targets": targets}),
        ));
        assert_eq!(app.popup.active.selected_name(), Some("current"));
    }
    app.handle_paste("cur");
    assert_eq!(app.popup.active.selected_name(), Some("cur"));
    draw(&mut app, &mut terminal);
    app.handle_key(key(KeyCode::Tab));
    assert_eq!(app.input.text(), "/fork cur");
    draw(&mut app, &mut terminal);
    app.handle_key(key(KeyCode::Enter));
    assert!(
        matches!(&app.drain_intents()[..], [AppIntent::ForkSession { target_uuid }] if target_uuid == "cur")
    );
}

#[tokio::test]
async fn rewind_posts_the_exact_selected_id_even_when_trimming_would_select_another_row() {
    let gateway =
        FakeGateway::start_with_replies(HashMap::from([(REWIND, (200, r#"{"ok":true}"#))])).await;
    let mut runner = Runner::connect(&gateway, test_app()).await;
    runner.app.handle_event(user_input_event(
        "branch_targets",
        json!({"targets":[
            {"uuid":" message ", "content":"chosen"}, {"uuid":"message", "content":"another"}
        ]}),
    ));
    runner.app.handle_paste("/rewind");
    assert!(runner.redraw().await.contains("chosen"));
    assert_eq!(runner.app.popup.active.selected_name(), Some(" message "));
    runner.app.handle_key(key(KeyCode::Enter));
    runner.flush().await;
    assert_eq!(
        gateway.session_requests.lock().unwrap().last().unwrap().1["target_uuid"],
        " message "
    );
}

async fn branch_recorder() -> FakeGateway {
    FakeGateway::start_with_replies(HashMap::from([
        (FORK, (200, r#"{"session_id":"child"}"#)),
        (REWIND, (200, r#"{"ok":true}"#)),
        ("/api/session/subscribe", (200, "{}")),
        ("/api/session/unsubscribe", (200, "{}")),
    ]))
    .await
}

fn assert_branch_request(gateway: &FakeGateway, command: &str, target: &str) {
    let mut requests = gateway.session_requests.lock().unwrap();
    let (path, source) = if command == "/fork" {
        (FORK, "source_session_id")
    } else {
        (REWIND, "session_id")
    };
    let writes: Vec<_> = requests
        .drain(..)
        .filter(|(path, _)| matches!(path.as_str(), FORK | REWIND))
        .collect();
    assert_eq!(
        &writes[..],
        &[(
            path.into(),
            json!({source: "test-session", "target_uuid":target})
        )]
    );
}

#[tokio::test]
async fn manual_branch_commands_allow_extra_separators_and_reject_empty_arguments() {
    let gateway = branch_recorder().await;
    for command in ["/fork", "/rewind"] {
        let mut runner = Runner::connect(&gateway, test_app()).await;
        for empty in ["", " ", "   \t "] {
            runner.command(&format!("{command}{empty}")).await;
            assert!(runner.app.toast.as_ref().unwrap().message.contains("Usage"));
        }
        assert!(gateway.session_requests.lock().unwrap().is_empty());
        runner.command(&format!("{command}   beta \t")).await;
        assert_branch_request(&gateway, command, "beta");
    }
}

#[tokio::test]
async fn branch_tab_and_enter_keep_the_exact_displayed_target() {
    let gateway = branch_recorder().await;
    for command in ["/fork", "/rewind"] {
        for (other, chosen) in [
            ("current", " current"),
            ("current", "current "),
            ("beta ", " beta "),
            ("Current", "current"),
        ] {
            let mut runner = Runner::connect(&gateway, test_app()).await;
            runner.app.handle_event(user_input_event(
                "branch_targets",
                json!({"targets":[
                    {"uuid":other,"content":"other"}, {"uuid":chosen,"content":"chosen"}
                ]}),
            ));
            runner.app.handle_paste(command);
            runner.app.handle_key(key(KeyCode::Down));
            assert!(runner.redraw().await.contains("chosen"));
            assert_eq!(runner.app.popup.active.selected_name(), Some(chosen));
            runner.app.handle_key(key(KeyCode::Tab));
            assert_eq!(runner.app.input.text(), format!("{command} {chosen}"));
            assert_eq!(runner.app.popup.active.selected_name(), Some(chosen));
            runner.redraw().await;
            runner.app.handle_key(key(KeyCode::Enter));
            runner.flush().await;
            assert_branch_request(&gateway, command, chosen);
        }
    }
}

#[tokio::test]
async fn branch_paste_prefers_an_exact_id_then_ignores_separator_noise() {
    let gateway = branch_recorder().await;
    for command in ["/fork", "/rewind"] {
        for (argument, target) in [
            (" beta ", " beta "),
            ("   beta  \r\n", "beta"),
            ("   beta \r\n", "beta "),
            (" beta", "beta"),
            ("beta ", "beta "),
            ("current", "current"),
        ] {
            let mut runner = Runner::connect(&gateway, test_app()).await;
            runner.app.handle_event(user_input_event(
                "branch_targets",
                json!({"targets":[
                    {"uuid":"beta","content":"plain"}, {"uuid":"beta ","content":"trailing"},
                    {"uuid":" beta ","content":"both"}, {"uuid":"Current","content":"uppercase"},
                    {"uuid":"current","content":"sentinel"}
                ]}),
            ));
            runner.app.handle_paste(&format!("{command} {argument}"));
            runner.redraw().await;
            assert_eq!(runner.app.popup.active.selected_name(), Some(target));
            runner.app.handle_key(key(KeyCode::Enter));
            runner.flush().await;
            assert_branch_request(&gateway, command, target);
        }
    }
}

#[tokio::test]
async fn branch_paste_survives_loading_and_unseen_targets_still_require_a_frame() {
    let gateway = FakeGateway::start_with_replies(HashMap::from([
        (BRANCHES, (200, FRESH)),
        (REWIND, (200, r#"{"ok":true}"#)),
    ]))
    .await;
    let mut runner = Runner::connect(&gateway, test_app()).await;
    runner.app.handle_paste("/rewind   current");
    runner.flush().await;
    runner.app.handle_key(key(KeyCode::Enter));
    assert_eq!(runner.app.input.text(), "/rewind   current");
    runner.receive().await;
    runner.app.handle_key(key(KeyCode::Enter));
    assert!(!runner.app.input.is_empty());
    runner.redraw().await;
    runner.app.handle_key(key(KeyCode::Enter));
    runner.flush().await;
    assert_branch_request(&gateway, "/rewind", "current");
}

#[tokio::test]
async fn typed_branch_arguments_survive_closing_and_reopening_the_picker() {
    let gateway = branch_recorder().await;
    for command in ["/fork", "/rewind"] {
        for (suffix, target) in [("   beta  ", "beta"), (" current ", "current ")] {
            let mut runner = Runner::connect(&gateway, test_app()).await;
            runner.app.handle_event(user_input_event("branch_targets", json!({"targets":[
                {"uuid":"current","content":"sentinel"}, {"uuid":"current ","content":"separate"},
                {"uuid":"beta","content":"plain"}
            ]})));
            for ch in format!("{command}{suffix}").chars() {
                runner.app.handle_key(key(KeyCode::Char(ch)));
            }
            assert_eq!(runner.app.popup.active.selected_name(), Some(target));
            runner.app.handle_key(key(KeyCode::Esc));
            runner.app.handle_key(key(KeyCode::Enter));
            assert_eq!(runner.app.popup.active.selected_name(), Some(target));
            runner.redraw().await;
            runner.app.handle_key(key(KeyCode::Enter));
            runner.flush().await;
            assert_branch_request(&gateway, command, target);
        }
    }
}
