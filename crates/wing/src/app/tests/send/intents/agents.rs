use std::sync::atomic::{AtomicUsize, Ordering};

use crossterm::event::{KeyEvent, KeyModifiers};
use wing_api_client::models::{AgentsResponse, CommandsResponse};

use super::*;
use crate::app::intent::GatewayDirectory;

const AGENTS: &str = r#"{"agents":["writer","review"],"default_agent":"writer"}"#;

#[tokio::test]
async fn typing_and_waiting_keys_keep_the_draft_and_share_a_single_lookup() {
    let gateway = FakeGateway::start_with_replies(HashMap::from([
        ("/api/agents", (200, AGENTS)),
        ("/api/session/update", (200, r#"{"ok":true}"#)),
    ]))
    .await;
    let release = gateway.pause("/api/agents");
    let mut runner = Runner::connect(&gateway, test_app()).await;
    for character in "/agents review".chars() {
        runner.app.handle_key(key(KeyCode::Char(character)));
        runner.flush().await;
    }
    gateway.wait_request("/api/agents").await;
    assert!(runner.redraw().await.contains("Loading agent templates"));

    let paste = "x".repeat(201);
    runner.app.handle_paste(&paste);
    runner.app.handle_key(key(KeyCode::Left));
    let cursor = (runner.app.input.cursor_row, runner.app.input.cursor_col);
    let draft = runner.app.input.text();
    assert!(draft.contains("Pasted text"));
    for code in [
        KeyCode::Enter,
        KeyCode::Char('\r'),
        KeyCode::Char('\n'),
        KeyCode::Tab,
    ] {
        runner.app.handle_key(key(code));
        assert_eq!(runner.app.input.text(), draft);
        assert_eq!(
            runner.app.input.expand_and_get_text(),
            format!("/agents review{paste}")
        );
        assert_eq!(
            (runner.app.input.cursor_row, runner.app.input.cursor_col),
            cursor
        );
        assert!(runner.app.drain_intents().is_empty());
        assert!(runner.app.toast.is_none());
    }
    runner
        .app
        .handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::SHIFT));
    assert_eq!(runner.app.input.line_count(), 2);
    runner.app.input.set_text("/agents ");
    runner.app.update_popup_from_input();
    runner.app.handle_paste("wri");
    runner.app.handle_key(key(KeyCode::Esc));
    runner.app.handle_key(key(KeyCode::Enter));
    assert!(runner.app.popup.active.is_agents_panel());
    assert!(
        runner.app.drain_intents().is_empty(),
        "reopen joins the pending lookup"
    );
    runner.execute(AppIntent::FetchAgents).await;
    assert!(runner.app.should_draw_now());
    release.notify_one();
    runner.receive().await;
    assert!(
        runner.app.input_dirty,
        "candidate changes bypass the frame gate"
    );
    assert_eq!(runner.app.popup.active.selected_name(), Some("writer"));
    assert!(runner.redraw().await.contains("writer"));
    runner.app.handle_key(key(KeyCode::Char('\n')));
    runner.flush().await;

    runner.enter("/agents ").await;
    runner.app.handle_key(key(KeyCode::Down));
    runner.app.handle_fetch_result(FetchResult {
        session_id: String::new(),
        payload: FetchPayload::Directory {
            client_id: "fake-gw".into(),
            directory: GatewayDirectory::Commands(CommandsResponse {
                commands: Vec::new(),
            }),
        },
    });
    assert_eq!(runner.app.popup.active.selected_name(), Some("review"));
    runner.redraw().await;
    runner.app.handle_key(key(KeyCode::Enter));
    runner.flush().await;
    let requests = gateway.session_requests.lock().unwrap();
    assert_eq!(
        requests
            .iter()
            .map(|(path, _)| path.as_str())
            .collect::<Vec<_>>(),
        ["/api/agents", "/api/session/update", "/api/session/update"]
    );
    assert_eq!(requests[1].1["agent"], "writer");
    assert_eq!(requests[2].1["agent"], "review");
}

#[tokio::test]
async fn empty_and_failed_directories_stay_visible_until_explicit_retry() {
    let replies = [
        (
            503,
            r#"{"error":"unavailable","detail":"fixture"}"#,
            "Template load failed",
        ),
        (200, "invalid json", "Invalid template response"),
        (
            504,
            r#"{"error":"gateway_timeout","detail":"fixture"}"#,
            "Template request timed out",
        ),
        (
            200,
            r#"{"agents":[],"default_agent":"writer"}"#,
            "No agent templates",
        ),
    ];
    let attempts = AtomicUsize::new(0);
    let gateway = FakeGateway::start_with_session_handler(move |path, _| {
        assert_eq!(path, "/api/agents");
        let reply = replies.get(attempts.fetch_add(1, Ordering::Relaxed));
        Some(reply.map_or((200, AGENTS.into()), |(code, body, _)| {
            (*code, (*body).into())
        }))
    })
    .await;
    let mut runner = Runner::connect(&gateway, test_app()).await;
    runner.enter("/agents review").await;
    for (_, _, message) in replies {
        assert!(runner.app.should_draw_now());
        runner.receive().await;
        assert!(
            runner.app.input_dirty,
            "failed lookup bypasses the frame gate"
        );
        let frame = runner.redraw().await;
        assert!(frame.contains(message), "{frame}");
        assert!(frame.contains("Esc → Enter"), "{frame}");
        let mut narrow = test_terminal(44, 19);
        draw(&mut runner.app, &mut narrow);
        let frame = frame_text(narrow.backend().buffer());
        assert!(
            frame.contains(message) && frame.contains("Esc → Enter"),
            "{frame}"
        );
        runner.app.update_popup();
        for code in [KeyCode::Enter, KeyCode::Tab, KeyCode::Left, KeyCode::Right] {
            runner.app.handle_key(key(code));
        }
        assert_eq!(runner.app.input.text(), "/agents review");
        assert!(runner.app.drain_intents().is_empty());
        assert!(runner.app.toast.is_none());
        runner.app.handle_key(key(KeyCode::Esc));
        runner.app.handle_key(key(KeyCode::Char('\r')));
        runner.flush().await;
    }
    runner.receive().await;
    assert_eq!(runner.app.popup.active.selected_name(), Some("review"));
    assert_eq!(gateway.session_requests.lock().unwrap().len(), 5);
}

#[tokio::test]
async fn late_directory_replies_cannot_reopen_a_closed_panel_or_cross_connections() {
    let gateway =
        FakeGateway::start_with_replies(HashMap::from([("/api/agents", (200, AGENTS))])).await;
    let release = gateway.pause("/api/agents");
    let mut runner = Runner::connect(&gateway, test_app()).await;
    runner.enter("/agents review").await;
    gateway.wait_request("/api/agents").await;
    runner.app.handle_key(key(KeyCode::Esc));
    release.notify_one();
    runner.receive().await;
    runner.app.update_popup();
    assert!(!runner.app.popup.active.is_active());
    assert!(runner.app.drain_intents().is_empty());
    runner.app.handle_key(key(KeyCode::Enter));
    assert_eq!(runner.app.popup.active.selected_name(), Some("review"));
    assert!(runner.app.drain_intents().is_empty());

    runner.app.set_connected(false);
    runner.transport = None;
    assert!(
        runner
            .redraw()
            .await
            .contains("Agent templates unavailable offline")
    );
    assert!(runner.app.popup.cache.agents.is_empty());
    runner.app.handle_key(key(KeyCode::Esc));
    runner.app.handle_key(key(KeyCode::Enter));
    assert!(runner.app.drain_intents().is_empty());
    let fresh =
        FakeGateway::start_with_replies(HashMap::from([("/api/agents", (200, AGENTS))])).await;
    let fresh_release = fresh.pause("/api/agents");
    let mut transport = connect(&fresh).await;
    transport.client_id = "fresh-fixture".into();
    runner.transport = Some(transport);
    runner.app.set_connected(true);
    assert!(runner.redraw().await.contains("Templates not loaded"));
    runner.app.handle_key(key(KeyCode::Esc));
    runner.app.handle_key(key(KeyCode::Enter));
    runner.flush().await;
    fresh.wait_request("/api/agents").await;
    apply_fetch_result(
        &mut runner.app,
        &mut runner.transport,
        &mut runner.sends,
        &runner.tx,
        FetchResult {
            session_id: String::new(),
            payload: FetchPayload::Directory {
                client_id: "fake-gw".into(),
                directory: GatewayDirectory::Agents(Ok(AgentsResponse {
                    agents: vec!["stale-template".into()],
                    default_agent: "stale-template".into(),
                })),
            },
        },
    );
    assert!(runner.redraw().await.contains("Loading agent templates"));
    assert!(runner.app.popup.cache.agents.is_empty());
    fresh_release.notify_one();
    runner.receive().await;
    assert_eq!(runner.app.popup.active.selected_name(), Some("review"));
    assert!(runner.app.drain_intents().is_empty());
}

#[tokio::test]
async fn keys_captured_before_the_candidate_frame_cannot_confirm_it() {
    let gateway = FakeGateway::start_with_replies(HashMap::from([
        ("/api/agents", (200, AGENTS)),
        ("/api/session/update", (200, r#"{"ok":true}"#)),
    ]))
    .await;
    let release = gateway.pause("/api/agents");
    let mut runner = Runner::connect(&gateway, test_app()).await;
    runner.enter("/agents rev").await;
    gateway.wait_request("/api/agents").await;
    assert!(runner.redraw().await.contains("Loading agent templates"));

    let (keys, mut queued) = mpsc::channel(2);
    for code in [KeyCode::Enter, KeyCode::Tab] {
        keys.send(crate::tui::TermEvent::Key(
            key(code),
            std::time::Instant::now(),
        ))
        .await
        .unwrap();
    }
    release.notify_one();
    runner.receive().await;
    assert!(runner.redraw().await.contains("review"));
    while let Ok(crate::tui::TermEvent::Key(event, observed_at)) = queued.try_recv() {
        runner.app.handle_key_at(event, observed_at);
    }
    assert_eq!(runner.app.input.text(), "/agents rev");
    assert!(runner.app.drain_intents().is_empty());
    runner.app.handle_key(key(KeyCode::Enter));
    runner.flush().await;
    let requests = gateway.session_requests.lock().unwrap();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[1].0, "/api/session/update");
    assert_eq!(requests[1].1["agent"], "review");
}

#[test]
fn failed_send_recovery_closes_a_stale_template_panel() {
    let mut app = test_app();
    app.popup.cache.agents = vec![("review".into(), String::new())];
    app.handle_paste("/agents rev");
    draw(&mut app, &mut test_terminal(100, 30));
    assert!(app.agents_visible_at.is_some());
    app.chat.push_pending(
        "old-send".into(),
        Submission::new("recovered text", vec![image(1, 8)]),
    );
    app.handle_fetch_result(FetchResult {
        session_id: "test-session".into(),
        payload: FetchPayload::SendFinished {
            request_id: "old-send".into(),
            outcome: SendOutcome::Unsent("Upload failed".into()),
        },
    });
    let restored = "/agents rev\nrecovered text[Image #1 8×8 8B]";
    assert_eq!(app.input.text(), restored);
    assert!(!app.popup.active.is_active());
    for code in [KeyCode::Tab, KeyCode::Enter] {
        app.handle_key(key(code));
        assert_eq!(app.input.text(), restored);
        assert!(app.drain_intents().is_empty());
    }
}

#[test]
fn hidden_template_candidates_cannot_be_confirmed_after_resize() {
    let mut app = test_app();
    app.popup.cache.agents = vec![("review".into(), String::new())];
    app.handle_paste("/agents rev");
    draw(&mut app, &mut test_terminal(100, 19));
    assert!(app.agents_visible_at.is_some());
    draw(&mut app, &mut test_terminal(4, 19));
    assert!(app.agents_visible_at.is_none());
    for code in [KeyCode::Tab, KeyCode::Enter] {
        app.handle_key(key(code));
        assert_eq!(app.input.text(), "/agents rev");
        assert!(app.drain_intents().is_empty());
    }
    draw(&mut app, &mut test_terminal(100, 19));
    app.handle_key(key(KeyCode::Enter));
    assert!(
        matches!(app.drain_intents().as_slice(), [AppIntent::UpdateSession(update)] if update.agent.as_deref() == Some("review"))
    );
}
