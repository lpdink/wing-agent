//! Drive composer and session actions through the production intent dispatcher.

mod branches;

use crossterm::event::KeyCode;
use serde_json::{Value, json};

use super::*;
use crate::app::intent::AppIntent;
use crate::app::runner::{apply_fetch_result, execute_intent};
use crate::ui::chat_view::ChatCell;

struct Runner {
    app: crate::app::App,
    transport: Option<Transport>,
    endpoint: GatewayEndpoint,
    writer: Vec<u8>,
    tx: mpsc::Sender<FetchResult>,
    rx: mpsc::Receiver<FetchResult>,
    sends: Option<tokio::task::JoinHandle<()>>,
}

impl Runner {
    async fn connect(gateway: &FakeGateway, app: crate::app::App) -> Self {
        let (tx, rx) = mpsc::channel(16);
        Self {
            app,
            transport: Some(connect(gateway).await),
            endpoint: gateway.endpoint(),
            writer: Vec::new(),
            tx,
            rx,
            sends: None,
        }
    }

    async fn execute(&mut self, intent: AppIntent) {
        execute_intent(
            &mut self.app,
            &mut self.transport,
            &mut self.endpoint,
            &mut self.writer,
            intent,
            &self.tx,
            &mut self.sends,
        )
        .await;
    }

    async fn flush(&mut self) {
        for intent in self.app.drain_intents() {
            self.execute(intent).await;
        }
    }

    async fn command(&mut self, command: &str) {
        assert!(
            self.app.try_frontend_command(command),
            "unknown command {command}"
        );
        self.flush().await;
    }

    async fn enter(&mut self, text: &str) {
        self.app.input.set_text(text);
        self.app.handle_key(key(KeyCode::Enter));
        self.flush().await;
    }

    async fn receive(&mut self) {
        let result = wait_for_receipt(&mut self.rx).await;
        apply_fetch_result(
            &mut self.app,
            &mut self.transport,
            &mut self.sends,
            &self.tx,
            result,
        );
    }

    async fn redraw(&mut self) -> String {
        self.flush().await;
        let mut terminal = test_terminal(120, 38);
        draw(&mut self.app, &mut terminal);
        frame_text(terminal.backend().buffer())
    }
}

#[tokio::test]
async fn draft_composer_dispatches_preview_directories_and_first_submission_then_resets() {
    let gateway = FakeGateway::start_with_session_handler(|path, request| {
        let body = match path {
            "/api/agent/resolve" => {
                let mut agent: Value = serde_json::from_str(DRAFT_RESOLVE).unwrap();
                if let Some(thinking) = request["thinking"].as_bool() {
                    agent["thinking"] = json!(thinking);
                }
                agent
            }
            path if path.starts_with("/api/session/info?session_id=") => json!({
                "template_name":"draft-default", "model":"active-after-send", "api_url":"http://fixture.invalid",
                "tools":[], "tool_refs":[], "total_tokens":0, "context_window_tokens":200000, "thinking":false, "yolo":false,
                "context_stats":{"message_count":0,"total_tokens":0},
            }),
            "/api/commands" => json!({"commands":[{"name":"/inspect"}]}),
            "/api/models" => json!({"providers":[{"provider":"fixture-provider","models":[{"id":"fixture-model","name":"call-name"}]}]}),
            "/api/agents" => json!({"agents":["draft-default","review"],"default_agent":"draft-default"}),
            _ => return successful_draft_reply(path, request),
        };
        Some((200, body.to_string()))
    }).await;
    let mut runner = Runner::connect(&gateway, draft_app()).await;
    runner.command("/context").await;
    assert!(
        runner
            .app
            .toast
            .as_ref()
            .unwrap()
            .message
            .contains("Use /sync")
    );
    runner.execute(AppIntent::ResolveDraft).await;
    runner.receive().await;
    runner.execute(AppIntent::FetchCommands).await;
    runner.execute(AppIntent::FetchModels).await;
    runner.execute(AppIntent::FetchAgents).await;
    for _ in 0..3 {
        runner.receive().await;
    }
    assert_eq!(runner.app.popup.cache.commands[0].name, "/inspect");
    assert_eq!(runner.app.model_sources[0].models[0].id, "fixture-model");
    assert!(
        runner
            .app
            .popup
            .cache
            .agents
            .iter()
            .any(|(agent, _)| agent == "review")
    );
    runner.execute(AppIntent::FetchInfo).await;
    runner.execute(AppIntent::FetchBranches).await;
    runner.command("/think off").await;
    runner.receive().await;
    assert!(!runner.app.status.thinking);
    runner.command("/context").await;
    runner.command("/skills").await;
    let frame = runner.redraw().await;
    for text in [
        "Resolved Draft Model",
        "Messages: 0",
        "Tokens: 0 / 200000",
        "Keep recent tokens: 30000",
        "Tools: Read",
        "Fixture system prompt",
        "Fixture skills",
    ] {
        assert!(frame.contains(text), "missing {text:?} from {frame}");
    }
    assert!(
        gateway
            .request_paths
            .lock()
            .unwrap()
            .iter()
            .all(|path| !path.starts_with("/api/session/"))
    );

    runner.enter("first from the composer").await;
    runner.receive().await;
    let id = runner.app.session_id().unwrap().to_owned();
    runner.app.handle_event(switch_snapshot(&id));
    runner.receive().await;
    runner.enter("followup from the composer").await;
    runner.receive().await;
    runner.receive().await;
    assert_eq!(runner.app.status.model, "active-after-send");
    let frames = wait_for_frames(&gateway, 1).await;
    let frame: Value = serde_json::from_str(&frames[0]).unwrap();
    assert_eq!(frame["session_id"], id);
    assert_eq!(frame["content"], "followup from the composer");

    runner.command("/new").await;
    runner.receive().await;
    assert_eq!(runner.app.session_id(), None);
    assert!(runner.app.status.thinking);
    let requests = gateway.session_requests.lock().unwrap();
    let lifecycle: Vec<_> = requests
        .iter()
        .filter(|(path, _)| path.starts_with("/api/session/") && !path.contains('?'))
        .collect();
    assert_eq!(lifecycle.len(), 4);
    let (path, create) = lifecycle[0];
    assert_eq!(path, "/api/session/create");
    assert_eq!(create["session_id"], id);
    assert_eq!(create["template_name"], "draft-default");
    assert_eq!(create["workspace"], "/launch");
    assert_eq!(create["thinking"], false);
    assert_eq!(
        lifecycle[1],
        &(
            "/api/session/subscribe".into(),
            json!({"session_id":id, "replay":true})
        )
    );
    let (path, message) = lifecycle[2];
    assert_eq!(path, "/api/session/send");
    assert_eq!(message["session_id"], id);
    assert_eq!(message["content"], "first from the composer");
    assert!(!message["request_id"].as_str().unwrap().is_empty());
    assert_eq!(
        lifecycle[3],
        &("/api/session/unsubscribe".into(), json!({"session_id":id}))
    );
}

#[tokio::test]
async fn session_actions_use_the_active_id_and_project_success_or_gateway_rejection() {
    let fail_info = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let info_fault = fail_info.clone();
    let gateway = FakeGateway::start_with_session_handler(move |path, request| {
        let body = match path {
            "/api/session/info?session_id=test-session" if !info_fault.load(std::sync::atomic::Ordering::SeqCst) => json!({
                "template_name":"review", "model":"active-model", "api_url":"http://fixture.invalid", "tools":["Read"], "tool_refs":["Read"],
                "total_tokens":14, "context_window_tokens":4000, "thinking":true, "yolo":false,
                "context_stats":{"message_count":2,"total_tokens":14}, "system_prompt":"Session instructions",
            }),
            "/api/session/info?session_id=test-session" => return Some((503, r#"{"error":"unavailable","detail":"details busy"}"#.into())),
            "/api/session/branches?session_id=test-session" => json!({"targets":[{"uuid":"anchor","content":"prior prompt"}]}),
            "/api/session/update" if request["title"] == "refused" => return Some((400, r#"{"error":"bad_request","detail":"name rejected"}"#.into())),
            "/api/session/tag" if request.get("remove").is_some() => return Some((503, r#"{"error":"unavailable","detail":"tag service busy"}"#.into())),
            "/api/session/tag" => json!({"ok":true,"session_id":"test-session","tags":["pin"]}),
            "/api/session/update" | "/api/session/interrupt" => json!({"ok":true}),
            "/api/session/compact" => json!({"ok":true,"original_tokens":14,"compressed_tokens":8}),
            "/api/session/rewind" if request["target_uuid"] != "anchor" => return Some((404, r#"{"error":"not_found","detail":"anchor missing"}"#.into())),
            "/api/session/rewind" => json!({"ok":true}),
            "/api/session/fork" => json!({"session_id":"forked"}),
            _ => return successful_draft_reply(path, request),
        };
        Some((200, body.to_string()))
    }).await;
    let mut runner = Runner::connect(&gateway, test_app()).await;
    runner.execute(AppIntent::FetchInfo).await;
    runner.receive().await;
    assert_eq!(runner.app.status.agent.as_deref(), Some("review"));
    assert_eq!(runner.app.status.total_tokens, 14);
    runner.execute(AppIntent::FetchBranches).await;
    runner.receive().await;
    assert_eq!(
        runner.app.popup.cache.branches,
        [("anchor".into(), "prior prompt".into())]
    );
    runner.command("/context").await;
    runner.receive().await;
    runner.command("/skills").await;
    runner.receive().await;
    assert!(runner.app.chat.cells.iter().any(|cell| matches!(cell.cell(), ChatCell::SystemMessage(text) if text.contains("Tokens: 14 / 4000") && text.contains("Session instructions"))));
    assert!(runner.app.chat.cells.iter().any(
        |cell| matches!(cell.cell(), ChatCell::SystemMessage(text) if text == "No skills loaded.")
    ));
    fail_info.store(true, std::sync::atomic::Ordering::SeqCst);
    for (command, label) in [("/context", "Context info"), ("/skills", "Skills info")] {
        runner.command(command).await;
        runner.receive().await;
        let toast = &runner.app.toast.as_ref().unwrap().message;
        assert!(toast.contains(label) && toast.contains("details busy"));
    }

    runner.command("/title confirmed").await;
    runner.command("/think off").await;
    assert_eq!(runner.app.status.session_name.as_deref(), Some("confirmed"));
    assert!(!runner.app.status.thinking);
    runner.command("/title refused").await;
    assert_eq!(runner.app.status.session_name.as_deref(), Some("confirmed"));
    assert!(runner.app.chat.cells.iter().any(
        |cell| matches!(cell.cell(), ChatCell::ErrorMessage(text) if text.contains("name rejected"))
    ));
    runner
        .execute(AppIntent::SetSessionPin { pinned: true })
        .await;
    assert!(runner.app.status.pinned);
    runner
        .execute(AppIntent::SetSessionPin { pinned: false })
        .await;
    assert!(runner.app.status.pinned);
    assert!(
        runner
            .app
            .toast
            .as_ref()
            .unwrap()
            .message
            .contains("tag service busy")
    );
    runner.command("/compact focus notes").await;
    runner.receive().await;
    assert!(!runner.app.compacting);
    assert!(
        runner
            .app
            .toast
            .as_ref()
            .unwrap()
            .message
            .contains("14 → 8")
    );
    runner.app.handle_key(key(KeyCode::Esc));
    runner.flush().await;
    runner.command("/rewind anchor").await;
    assert!(
        runner
            .app
            .toast
            .as_ref()
            .unwrap()
            .message
            .contains("Session rewound")
    );
    runner.command("/rewind refused").await;
    assert!(
        runner
            .app
            .toast
            .as_ref()
            .unwrap()
            .message
            .contains("anchor missing")
    );
    runner.command("/fork anchor").await;
    assert_eq!(runner.app.subscription_target(), Some("forked"));
    assert!(!runner.app.user_input_ready());
    runner.app.handle_event(switch_snapshot("forked"));
    assert_eq!(runner.app.session_id(), Some("forked"));
    assert!(runner.app.user_input_ready());

    let requests = gateway.session_requests.lock().unwrap();
    for (path, body) in [
        (
            "/api/session/tag",
            json!({"session_id":"test-session","add":["pin"]}),
        ),
        (
            "/api/session/tag",
            json!({"session_id":"test-session","remove":["pin"]}),
        ),
        (
            "/api/session/compact",
            json!({"session_id":"test-session","instruction":"focus notes"}),
        ),
        (
            "/api/session/interrupt",
            json!({"session_id":"test-session"}),
        ),
        (
            "/api/session/rewind",
            json!({"session_id":"test-session","target_uuid":"anchor"}),
        ),
        (
            "/api/session/fork",
            json!({"source_session_id":"test-session","target_uuid":"anchor"}),
        ),
        ("/api/session/subscribe", json!({"session_id":"forked"})),
        (
            "/api/session/unsubscribe",
            json!({"session_id":"test-session"}),
        ),
    ] {
        assert!(
            requests.contains(&(path.into(), body.clone())),
            "missing request {path} {body}"
        );
    }
}

#[tokio::test]
async fn unresolved_or_disconnected_draft_keeps_submissions_and_session_commands_stay_local() {
    let gateway = FakeGateway::start().await;
    let mut runner = Runner::connect(&gateway, draft_app()).await;
    for command in [
        "/title chosen",
        "/compact focus",
        "/fork anchor",
        "/rewind anchor",
    ] {
        runner.command(command).await;
        assert!(
            runner
                .app
                .toast
                .as_ref()
                .unwrap()
                .message
                .contains("Send a message to start a session")
        );
    }
    assert!(!runner.app.compacting);
    runner.app.handle_key(key(KeyCode::Esc));
    assert!(
        !runner
            .app
            .drain_intents()
            .iter()
            .any(|intent| matches!(intent, AppIntent::InterruptSession))
    );
    runner.app.input.set_text("pending until configured");
    runner.app.input.insert_image(image(0x07, 15));
    runner.app.handle_key(key(KeyCode::Enter));
    runner.flush().await;
    assert!(
        runner
            .app
            .toast
            .as_ref()
            .unwrap()
            .message
            .contains("settings are unavailable")
    );
    assert!(runner.app.input.text().contains("pending until configured"));
    assert!(runner.app.input.text().contains("Image #1"));
    runner.transport = None;
    runner.app.set_connected(false);
    runner.app.handle_key(key(KeyCode::Enter));
    runner.flush().await;
    assert!(
        runner
            .app
            .toast
            .as_ref()
            .unwrap()
            .message
            .contains("gateway disconnected")
    );
    assert!(runner.app.input.text().contains("pending until configured"));
    assert!(runner.app.input.text().contains("Image #1"));
    runner.command("/think off").await;
    assert!(
        runner
            .app
            .toast
            .as_ref()
            .unwrap()
            .message
            .contains("gateway disconnected")
    );
    assert!(gateway.request_paths.lock().unwrap().is_empty());
}

#[tokio::test]
async fn rejecting_first_http_send_restores_input_and_retries_the_same_session() {
    let reject = std::sync::atomic::AtomicBool::new(true);
    let gateway = FakeGateway::start_with_session_handler(move |path, request| {
        if path == "/api/session/send" && reject.swap(false, std::sync::atomic::Ordering::SeqCst) {
            return Some((
                400,
                r#"{"error":"bad_request","detail":"submission refused"}"#.into(),
            ));
        }
        if path.starts_with("/api/session/info?") {
            return Some((
                503,
                r#"{"error":"unavailable","detail":"query unavailable"}"#.into(),
            ));
        }
        successful_draft_reply(path, request)
    })
    .await;
    let mut runner = Runner::connect(&gateway, draft_app()).await;
    runner.command("/sync").await;
    runner.receive().await;
    runner.app.input.set_text("retry my message");
    runner.app.input.insert_image(image(0xAB, 22));
    runner.app.handle_key(key(KeyCode::Enter));
    runner.flush().await;
    runner.receive().await;
    let id = runner.app.session_id().unwrap().to_owned();
    runner.app.handle_event(switch_snapshot(&id));
    runner.receive().await;
    assert!(runner.app.input.text().contains("retry my message"));
    assert!(runner.app.input.text().contains("Image #1"));
    assert!(
        runner
            .app
            .toast
            .as_ref()
            .unwrap()
            .message
            .contains("submission refused")
    );

    runner.app.handle_key(key(KeyCode::Enter));
    runner.flush().await;
    runner.receive().await;
    assert!(runner.app.input.is_empty());
    assert_eq!(gateway.uploads().len(), 2);
    assert!(gateway.frames().is_empty());
    let requests = gateway.session_requests.lock().unwrap();
    let sends: Vec<_> = requests
        .iter()
        .filter(|(path, _)| path == "/api/session/send")
        .collect();
    assert_eq!(sends.len(), 2);
    assert_eq!(
        requests
            .iter()
            .filter(|(path, _)| path == "/api/session/create")
            .count(),
        1
    );
    let first = &sends[0].1;
    let retry = &sends[1].1;
    assert_eq!(retry["session_id"], id);
    assert_eq!(retry["content"], first["content"]);
    assert_eq!(retry["media"], first["media"]);
    assert_ne!(retry["request_id"], first["request_id"]);
}

#[tokio::test]
async fn losing_the_subscription_during_upload_prevents_an_http_first_send() {
    let gateway = FakeGateway::start_with_session_handler(successful_draft_reply).await;
    let release = Arc::new(Notify::new());
    *gateway.route.lock().unwrap() = UploadRoute::OkAfter(release.clone());
    let mut runner = Runner::connect(&gateway, draft_app()).await;
    runner.command("/sync").await;
    runner.receive().await;
    runner.app.input.set_text("retain this image");
    runner.app.input.insert_image(image(0x9A, 17));
    runner.app.handle_key(key(KeyCode::Enter));
    runner.flush().await;
    runner.receive().await;
    let id = runner.app.session_id().unwrap().to_owned();
    runner.app.handle_event(switch_snapshot(&id));
    wait_for_uploads(&gateway, 1).await;
    gateway.events.send(Message::Close(None)).unwrap();
    let ws = &mut runner.transport.as_mut().unwrap().ws;
    assert!(
        tokio::time::timeout(Duration::from_secs(2), ws.recv_event())
            .await
            .unwrap()
            .is_none()
    );
    runner.app.note_connection_lost(ws.close_reason());
    release.notify_one();
    runner.receive().await;
    assert!(runner.app.input.text().contains("retain this image"));
    assert!(runner.app.input.text().contains("Image #1"));
    assert!(
        runner
            .app
            .toast
            .as_ref()
            .unwrap()
            .message
            .contains("active event subscription")
    );
    assert!(gateway.frames().is_empty());
    assert!(
        gateway
            .request_paths
            .lock()
            .unwrap()
            .iter()
            .all(|path| path != "/api/session/send")
    );
}

#[tokio::test]
async fn resume_from_a_failed_draft_subscription_drops_the_connection_when_cleanup_fails() {
    let gateway = FakeGateway::start_with_session_handler(|path, request| {
        if path == "/api/session/subscribe" {
            return None;
        }
        if path == "/api/session/unsubscribe" {
            return Some((
                503,
                r#"{"error":"unavailable","detail":"cannot confirm removal"}"#.into(),
            ));
        }
        successful_draft_reply(path, request)
    })
    .await;
    for open_first in [false, true] {
        let mut runner = Runner::connect(&gateway, draft_app()).await;
        runner.command("/sync").await;
        runner.receive().await;
        if open_first {
            runner.enter("keep this message").await;
            runner.receive().await;
            assert!(runner.app.input.text().contains("keep this message"));
        }
        runner.command("/session existing").await;
        assert!(runner.transport.is_none());
        assert!(!runner.app.connected);
        assert!(runner.app.session_id().is_none());
        if open_first {
            assert!(
                runner
                    .app
                    .toast
                    .as_ref()
                    .unwrap()
                    .message
                    .contains("retry after reconnecting")
            );
        }
    }
    let requests = gateway.session_requests.lock().unwrap();
    let resumes: Vec<_> = requests
        .iter()
        .filter(|(path, _)| path == "/api/session/resume")
        .collect();
    assert_eq!(
        resumes,
        [&(
            "/api/session/resume".into(),
            json!({"session_id":"existing"})
        )]
    );
    assert_eq!(
        requests
            .iter()
            .filter(|(path, _)| path == "/api/session/unsubscribe")
            .count(),
        2
    );
}

#[tokio::test]
async fn resetting_a_draft_discards_the_older_preview_reply() {
    let gateway = FakeGateway::start_with_session_handler(|path, request| {
        assert_eq!(path, "/api/agent/resolve");
        let mut reply: Value = serde_json::from_str(DRAFT_RESOLVE).unwrap();
        if request["thinking"] == false {
            reply["thinking"] = json!(false);
            reply["model"] = json!("late-preview");
        }
        Some((200, reply.to_string()))
    })
    .await;
    let pause = gateway.pause("/api/agent/resolve");
    let mut runner = Runner::connect(&gateway, draft_app()).await;
    runner.command("/think off").await;
    gateway.wait_request("/api/agent/resolve").await;
    gateway
        .paused_routes
        .lock()
        .unwrap()
        .remove("/api/agent/resolve");
    runner.command("/new").await;
    runner.receive().await;
    assert_eq!(runner.app.status.model, "draft-model-call");
    pause.notify_one();
    runner.receive().await;
    assert_eq!(runner.app.status.model, "draft-model-call");
    assert!(runner.app.status.thinking);
    assert!(runner.app.draft_mut().unwrap().request.thinking.is_none());
    let requests = gateway.session_requests.lock().unwrap();
    assert_eq!(
        requests.iter().map(|(_, body)| body).collect::<Vec<_>>(),
        [
            &json!({"workspace":"/launch","thinking":false}),
            &json!({"workspace":"/launch"}),
        ]
    );
}

#[tokio::test]
async fn retrying_an_open_draft_resumes_an_evicted_session_before_subscribing() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let subscribed = AtomicUsize::new(0);
    let gateway = FakeGateway::start_with_session_handler(move |path, request| {
        if path == "/api/session/subscribe" {
            match subscribed.fetch_add(1, Ordering::SeqCst) {
                0 => {
                    return Some((
                        503,
                        r#"{"error":"unavailable","detail":"subscription unavailable"}"#.into(),
                    ));
                }
                1 => {
                    return Some((
                        404,
                        r#"{"error":"not_found","detail":"session evicted"}"#.into(),
                    ));
                }
                _ => {}
            }
        }
        successful_draft_reply(path, request)
    })
    .await;
    let mut runner = Runner::connect(&gateway, draft_app()).await;
    runner.command("/sync").await;
    runner.receive().await;
    runner.enter("first after evict").await;
    runner.receive().await;
    assert_eq!(runner.app.session_id(), None);
    assert_eq!(runner.app.input.text(), "first after evict");
    runner.app.handle_key(key(KeyCode::Enter));
    runner.flush().await;
    runner.receive().await;
    runner.receive().await;
    let id = runner.app.session_id().unwrap();
    let requests = gateway.session_requests.lock().unwrap();
    assert_eq!(
        requests
            .iter()
            .map(|(path, _)| path.as_str())
            .collect::<Vec<_>>(),
        [
            "/api/agent/resolve",
            "/api/session/create",
            "/api/session/subscribe",
            "/api/session/subscribe",
            "/api/session/resume",
            "/api/session/subscribe",
            "/api/session/send",
        ]
    );
    assert!(
        requests[1..]
            .iter()
            .all(|(_, body)| body["session_id"] == id)
    );
    assert_eq!(requests[5].1["replay"], true);
    assert_eq!(requests[6].1["content"], "first after evict");
}

#[tokio::test]
async fn failed_cleanup_on_missing_session_recovery_preserves_input_in_an_offline_draft() {
    use crate::app::runner::recover_subscription;
    use crate::app::transport::Recovery;

    let gateway = FakeGateway::start_with_replies(HashMap::from([
        ("/api/session/subscribe", (200, "{}")),
        (
            "/api/session/resume",
            (404, r#"{"error":"not_found","detail":"session gone"}"#),
        ),
        (
            "/api/session/unsubscribe",
            (
                503,
                r#"{"error":"unavailable","detail":"unsubscribe uncertain"}"#,
            ),
        ),
    ]))
    .await;
    let mut runner = Runner::connect(&gateway, test_app()).await;
    runner.command("/sync").await;
    runner.app.handle_event(switch_snapshot("test-session"));
    runner.app.input.set_text("preserve composer contents");
    runner.app.set_connected(false);
    let outcome = recover_subscription(&mut runner.app, &mut runner.transport)
        .await
        .unwrap();
    assert_eq!(outcome, Recovery::Missing);
    assert_eq!(runner.app.session_id(), None);
    assert!(!runner.app.connected);
    assert!(runner.transport.is_none());
    assert_eq!(runner.app.input.text(), "preserve composer contents");
    assert_eq!(
        gateway.request_paths.lock().unwrap().as_slice(),
        [
            "/api/session/subscribe",
            "/api/session/resume",
            "/api/session/unsubscribe",
        ]
    );
}

#[tokio::test]
async fn opening_a_draft_holds_session_switches_until_subscription_finishes() {
    let gateway = FakeGateway::start_with_session_handler(successful_draft_reply).await;
    let release = gateway.pause("/api/session/subscribe");
    let mut runner = Runner::connect(&gateway, draft_app()).await;
    runner.command("/sync").await;
    runner.receive().await;
    runner.enter("first subscription waiting").await;
    gateway.wait_request("/api/session/subscribe").await;
    assert!(runner.app.draft_opening());
    for (command, action) in [("/new", "New draft"), ("/session existing", "Resume")] {
        runner.command(command).await;
        let message = &runner.app.toast.as_ref().unwrap().message;
        assert!(message.starts_with(action) && message.contains("wait for the current"));
    }
    runner.command("/think off").await;
    assert!(
        runner
            .app
            .toast
            .as_ref()
            .unwrap()
            .message
            .contains("finish the current draft operation")
    );
    assert!(runner.app.draft_opening());
    release.notify_one();
    runner.receive().await;
    runner.receive().await;
    assert!(runner.app.session_id().is_some());
    assert_eq!(
        gateway.request_paths.lock().unwrap().as_slice(),
        [
            "/api/agent/resolve",
            "/api/session/create",
            "/api/session/subscribe",
            "/api/session/send",
        ]
    );
}

#[tokio::test]
async fn recovering_a_timed_out_first_send_delivers_the_request_that_never_reached_the_inbox() {
    recover_timed_out_first_send(false).await;
}

#[tokio::test]
async fn recovering_a_timed_out_first_send_deduplicates_a_message_already_in_the_inbox() {
    recover_timed_out_first_send(true).await;
}

async fn recover_timed_out_first_send(first_was_accepted: bool) {
    let accepted = Arc::new(Mutex::new(Vec::<Value>::new()));
    let inbox = accepted.clone();
    let attempts = std::sync::atomic::AtomicUsize::new(0);
    let gateway = FakeGateway::start_with_session_handler(move |path, request| {
        if path != "/api/session/send" {
            if path.starts_with("/api/session/info?") {
                return Some((
                    503,
                    r#"{"error":"unavailable","detail":"query unavailable"}"#.into(),
                ));
            }
            return successful_draft_reply(path, request);
        }
        let first = attempts.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0;
        if first && !first_was_accepted {
            return Some((
                504,
                r#"{"error":"gateway_timeout","detail":"request did not reach the inbox"}"#.into(),
            ));
        }
        let mut inbox = inbox.lock().unwrap();
        if inbox.iter().any(|message| {
            message["session_id"] == request["session_id"]
                && message["request_id"] == request["request_id"]
        }) {
            return Some((
                400,
                r#"{"error":"bad_request","detail":"request_id already used in this session"}"#
                    .into(),
            ));
        }
        inbox.push(request.clone());
        successful_draft_reply(path, request)
    })
    .await;
    let release = gateway.pause("/api/session/send");
    let mut runner = Runner::connect(&gateway, draft_app()).await;
    runner.command("/sync").await;
    runner.receive().await;
    runner.app.input.set_text("deliver this first message once");
    runner.app.input.insert_image(image(0xAB, 22));
    runner.app.handle_key(key(KeyCode::Enter));
    runner.flush().await;
    runner.receive().await;
    let id = runner.app.session_id().unwrap().to_owned();
    runner.app.handle_event(switch_snapshot(&id));
    gateway.wait_request("/api/session/send").await;
    assert_eq!(
        accepted.lock().unwrap().len(),
        usize::from(first_was_accepted)
    );
    let result = tokio::time::timeout(Duration::from_secs(12), runner.rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(&result.payload, FetchPayload::SendFinished {
        outcome: SendOutcome::Uncertain(reason), ..
    } if reason.contains("timed out")));
    runner.app.handle_fetch_result(result);
    assert!(
        runner
            .app
            .toast
            .as_ref()
            .unwrap()
            .message
            .contains("Use /recover to retry the first message")
    );

    runner.enter("a different, later message").await;
    runner.receive().await;
    assert_eq!(runner.app.input.text(), "a different, later message");
    assert!(gateway.frames().is_empty());
    gateway
        .paused_routes
        .lock()
        .unwrap()
        .remove("/api/session/send");
    release.notify_one();
    runner.command("/recover").await;
    runner.receive().await;
    assert!(runner.app.first_send.is_none());
    assert!(runner.app.local_sends.is_empty());
    assert_eq!(runner.app.input.text(), "a different, later message");
    assert_eq!(gateway.uploads().len(), 1);
    {
        let requests = gateway.session_requests.lock().unwrap();
        let sends: Vec<_> = requests
            .iter()
            .filter(|(path, _)| path == "/api/session/send")
            .map(|(_, body)| body)
            .collect();
        assert_eq!(sends.len(), 2);
        assert_eq!(sends[0], sends[1]);
        assert_eq!(sends[0]["session_id"], id);
        assert_eq!(sends[0]["content"], "deliver this first message once");
        assert_eq!(sends[0]["media"].as_array().unwrap().len(), 1);
        assert_eq!(accepted.lock().unwrap().as_slice(), [sends[0].clone()]);
    }

    runner.app.handle_key(key(KeyCode::Enter));
    runner.flush().await;
    runner.receive().await;
    let frames = wait_for_frames(&gateway, 1).await;
    let frame: Value = serde_json::from_str(&frames[0]).unwrap();
    assert_eq!(frame["session_id"], id);
    assert_eq!(frame["content"], "a different, later message");
}

#[tokio::test]
async fn changing_session_or_resetting_the_draft_discards_unfinished_first_send_state() {
    let gateway = FakeGateway::start_with_session_handler(|path, request| match path {
        "/api/session/send" => Some((
            400,
            r#"{"error":"bad_request","detail":"input rejected"}"#.into(),
        )),
        path if path.starts_with("/api/session/info?") => Some((
            503,
            r#"{"error":"unavailable","detail":"query unavailable"}"#.into(),
        )),
        _ => successful_draft_reply(path, request),
    })
    .await;
    for next in ["/new", "/session existing"] {
        let mut runner = Runner::connect(&gateway, draft_app()).await;
        runner.command("/sync").await;
        runner.receive().await;
        runner.enter("rejected input").await;
        runner.receive().await;
        let id = runner.app.session_id().unwrap().to_owned();
        runner.app.handle_event(switch_snapshot(&id));
        runner.receive().await;
        assert_eq!(runner.app.input.text(), "rejected input");
        assert!(matches!(
            *runner.app.first_send.as_ref().unwrap().lock().unwrap(),
            crate::app::draft::FirstSend::Pending
        ));

        runner.command(next).await;
        if next == "/new" {
            runner.receive().await;
            assert!(runner.app.session_id().is_none());
        } else {
            runner.app.handle_event(switch_snapshot("existing"));
            assert_eq!(runner.app.session_id(), Some("existing"));
        }
        assert!(runner.app.first_send.is_none());
    }
}

#[tokio::test]
async fn settings_tools_report_a_disconnect_and_fetch_the_catalog_on_retry() {
    use crate::shared::panels::settings::test_support::tool_catalog;
    let gateway = FakeGateway::start_with_session_handler(|path, _| {
        (path == "/api/tools").then(|| (200, serde_json::to_string(&tool_catalog()).unwrap()))
    })
    .await;
    let mut runner = Runner::connect(&gateway, test_app()).await;
    let transport = runner.transport.take();
    let first = uuid::Uuid::new_v4();
    runner.execute(AppIntent::FetchSettingsTools(first)).await;
    assert!(matches!(
        wait_for_receipt(&mut runner.rx).await.payload,
        FetchPayload::SettingsTools(id, None) if id == first
    ));

    runner.transport = transport;
    let retry = uuid::Uuid::new_v4();
    runner.execute(AppIntent::FetchSettingsTools(retry)).await;
    let FetchPayload::SettingsTools(id, Some(catalog)) =
        wait_for_receipt(&mut runner.rx).await.payload
    else {
        panic!("expected a tool catalog after reconnecting");
    };
    assert_eq!(id, retry);
    assert!(
        catalog
            .tools
            .iter()
            .any(|tool| tool.ref_field == "lab.Lookup" && tool.llm_name == "LookupDocs")
    );
}
