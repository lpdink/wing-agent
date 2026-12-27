//! Drive composer and session actions through the production intent dispatcher.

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
        self.apply(result);
    }

    fn apply(&mut self, result: FetchResult) {
        apply_fetch_result(
            &mut self.app,
            &mut self.transport,
            &mut self.sends,
            &self.tx,
            result,
        );
    }

    fn branch_fetch(&mut self, text: &str) -> AppIntent {
        assert!(self.app.input.is_empty());
        type_branch_command(&mut self.app, text);
        let intents = self.app.drain_intents();
        assert!(
            matches!(intents.as_slice(), [AppIntent::FetchBranches { session_id, open_id }]
            if self.app.session_id() == Some(session_id) && self.app.popup.branch_is_loading(session_id, *open_id)),
            "{text}: {intents:?}",
        );
        intents.into_iter().next().unwrap()
    }

    async fn open_branch(&mut self, text: &str, target: &str) {
        let intent = self.branch_fetch(text);
        self.execute(intent).await;
        self.receive().await;
        assert_eq!(self.app.popup.active.selected_name(), Some(target));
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
                "tools":[], "total_tokens":0, "context_window_tokens":200000, "thinking":false, "yolo":false,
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
    runner.flush().await;
    type_branch_command(&mut runner.app, "/fork");
    let intents = runner.app.drain_intents();
    assert!(intents.is_empty(), "draft: {intents:?}");
    close_branch_popup(&mut runner.app);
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
    use std::sync::atomic::{AtomicBool, Ordering};
    let fail_info = Arc::new(AtomicBool::new(false));
    let offer_refused = Arc::new(AtomicBool::new(false));
    let info_fault = fail_info.clone();
    let refused_candidate = offer_refused.clone();
    let gateway = FakeGateway::start_with_session_handler(move |path, request| {
        let body = match path {
            "/api/session/info?session_id=test-session" if !info_fault.load(std::sync::atomic::Ordering::SeqCst) => json!({
                "template_name":"review", "model":"active-model", "api_url":"http://fixture.invalid", "tools":["Read"],
                "total_tokens":14, "context_window_tokens":4000, "thinking":true, "yolo":false,
                "context_stats":{"message_count":2,"total_tokens":14}, "system_prompt":"Session instructions",
            }),
            "/api/session/info?session_id=test-session" => return Some((503, r#"{"error":"unavailable","detail":"details busy"}"#.into())),
            "/api/session/branches?session_id=test-session" => {
                let uuid = if refused_candidate.load(Ordering::SeqCst) { "refused" } else { "anchor" };
                json!({"targets":[{"uuid":uuid,"content":"prior prompt"}]})
            }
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
    runner.flush().await;
    runner.open_branch("/fork", "anchor").await;
    assert!(runner.redraw().await.contains("prior prompt"));
    close_branch_popup(&mut runner.app);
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
    runner.open_branch("/rewind anchor", "anchor").await;
    runner.app.handle_key(key(KeyCode::Enter));
    runner.flush().await;
    assert!(
        runner
            .app
            .toast
            .as_ref()
            .unwrap()
            .message
            .contains("Session rewound")
    );
    offer_refused.store(true, Ordering::SeqCst);
    runner.open_branch("/rewind refused", "refused").await;
    runner.app.handle_key(key(KeyCode::Enter));
    runner.flush().await;
    assert!(
        runner
            .app
            .toast
            .as_ref()
            .unwrap()
            .message
            .contains("anchor missing")
    );
    offer_refused.store(false, Ordering::SeqCst);
    runner.open_branch("/fork anchor", "anchor").await;
    runner.app.handle_key(key(KeyCode::Enter));
    runner.flush().await;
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

fn type_branch_command(app: &mut crate::app::App, text: &str) {
    for ch in text.chars() {
        app.handle_key(key(KeyCode::Char(ch)));
    }
}

fn close_branch_popup(app: &mut crate::app::App) {
    app.handle_key(key(KeyCode::Esc));
    app.input.clear();
    assert!(!app.popup.active.is_active());
}

async fn switch_branch_session(runner: &mut Runner, target: &str, ready: bool) {
    use crate::app::runner::{Switch, adopt_new_session};

    let old = runner.app.session_id().map(str::to_owned);
    assert!(
        adopt_new_session(
            &mut runner.app,
            runner.transport.as_ref().unwrap(),
            old,
            target.into(),
            Switch::Resume,
        )
        .await
    );
    assert!(!runner.app.user_input_ready());
    if ready {
        runner.app.handle_event(switch_snapshot(target));
        assert_eq!(runner.app.session_id(), Some(target));
        assert!(runner.app.user_input_ready());
        let intents = runner.app.drain_intents();
        assert!(
            intents.iter().all(|intent| matches!(
                intent,
                AppIntent::FetchInfo | AppIntent::SetTitle(_) | AppIntent::SetProgramStatus(_)
            )),
            "{intents:?}"
        );
    }
}

async fn branch_gateway() -> FakeGateway {
    FakeGateway::start_with_replies(HashMap::from([
        ("/api/session/subscribe", (200, "{}")),
        ("/api/session/unsubscribe", (200, "{}")),
        ("/api/session/branches?session_id=test-session", (200, r#"{"targets":[{"uuid":"a-1","content":"ALPHA"},{"uuid":"current","content":"(current)"}]}"#)),
        ("/api/session/branches?session_id=target", (200, r#"{"targets":[{"uuid":"b-1","content":"BRAVO"},{"uuid":"current","content":"(current)"}]}"#)),
        ("/api/session/rewind", (200, r#"{"ok":true}"#)),
        ("/api/session/fork", (200, r#"{"session_id":"forked"}"#)),
    ])).await
}

fn branch_gets(gateway: &FakeGateway, session: &str) -> usize {
    let path = format!("/api/session/branches?session_id={session}");
    gateway
        .request_paths
        .lock()
        .unwrap()
        .iter()
        .filter(|request| **request == path)
        .count()
}

fn branch_writes(gateway: &FakeGateway) -> Vec<(String, Value)> {
    gateway
        .session_requests
        .lock()
        .unwrap()
        .iter()
        .filter(|(path, _)| matches!(path.as_str(), "/api/session/fork" | "/api/session/rewind"))
        .cloned()
        .collect()
}

async fn branch_picker_after_switch(command: &str, path: &str, session_key: &str) {
    let gateway = branch_gateway().await;
    let mut runner = Runner::connect(&gateway, test_app()).await;
    type_branch_command(&mut runner.app, "/fork");
    runner.flush().await;
    runner.receive().await;
    assert!(runner.redraw().await.contains("ALPHA"));
    close_branch_popup(&mut runner.app);
    switch_branch_session(&mut runner, "target", true).await;

    type_branch_command(&mut runner.app, command);
    let intents = runner.app.drain_intents();
    let issued_query = intents
        .iter()
        .any(|intent| matches!(intent, AppIntent::FetchBranches { .. }));
    let first = runner.redraw().await;
    for intent in intents {
        assert!(matches!(intent, AppIntent::FetchBranches { .. }));
        runner.execute(intent).await;
    }
    if issued_query {
        runner.receive().await;
    }
    let ready = runner.redraw().await;
    runner.app.handle_key(key(KeyCode::Enter));
    runner.flush().await;
    let get_count = branch_gets(&gateway, "target");
    assert_eq!(
        (
            get_count,
            first.contains("ALPHA"),
            ready.contains("ALPHA"),
            ready.contains("BRAVO"),
            branch_writes(&gateway)
        ),
        (
            1,
            false,
            false,
            true,
            vec![(
                path.into(),
                json!({(session_key):"target","target_uuid":"b-1"})
            )]
        ),
        "{command}",
    );
    assert!(gateway.frames().is_empty());
}

#[tokio::test]
async fn fork_picker_only_shows_and_submits_the_new_session() {
    branch_picker_after_switch("/fork", "/api/session/fork", "source_session_id").await;
}

#[tokio::test]
async fn rewind_picker_only_shows_and_submits_the_new_session() {
    branch_picker_after_switch("/rewind", "/api/session/rewind", "session_id").await;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AfterBranchConfirmation {
    KeepSession,
    AwaitSnapshot,
    SwitchSession,
    ReturnToSession,
    Reconnect,
}

async fn check_delayed_branch_confirmation(command: &str, path: &str, session_key: &str) {
    use AfterBranchConfirmation::*;

    for change in [
        KeepSession,
        AwaitSnapshot,
        SwitchSession,
        ReturnToSession,
        Reconnect,
    ] {
        let gateway = branch_gateway().await;
        let mut runner = Runner::connect(&gateway, test_app()).await;
        runner.open_branch(command, "a-1").await;
        runner.app.handle_key(key(KeyCode::Enter));
        let intents = runner.app.drain_intents();
        let selection = match (command, intents.as_slice()) {
            ("/fork", [AppIntent::ForkSession { selection }])
            | ("/rewind", [AppIntent::RewindSession { selection }]) => selection,
            _ => panic!("{command} {change:?}: {intents:?}"),
        };
        assert_eq!(selection.session_id, "test-session");
        assert_eq!(selection.target_uuid, "a-1");
        assert!(!runner.app.popup.active.is_active());
        assert!(runner.app.input.is_empty());
        assert!(branch_writes(&gateway).is_empty());

        match change {
            KeepSession => {}
            AwaitSnapshot => switch_branch_session(&mut runner, "target", false).await,
            SwitchSession => switch_branch_session(&mut runner, "target", true).await,
            ReturnToSession => {
                switch_branch_session(&mut runner, "target", true).await;
                switch_branch_session(&mut runner, "test-session", true).await;
            }
            Reconnect => {
                runner.app.set_connected(false);
                runner.app.set_connected(true);
            }
        }
        runner.execute(intents.into_iter().next().unwrap()).await;
        let expected = if change == KeepSession {
            vec![(
                path.into(),
                json!({(session_key):"test-session", "target_uuid":"a-1"}),
            )]
        } else {
            assert!(
                runner
                    .app
                    .toast
                    .as_ref()
                    .unwrap()
                    .message
                    .contains("select again")
            );
            Vec::new()
        };
        assert_eq!(branch_writes(&gateway), expected, "{command} {change:?}");
        assert!(gateway.frames().is_empty());
    }
}

#[tokio::test]
async fn fork_confirmation_survives_closing_the_picker_and_expires_on_switch() {
    check_delayed_branch_confirmation("/fork", "/api/session/fork", "source_session_id").await;
}

#[tokio::test]
async fn rewind_confirmation_survives_closing_the_picker_and_expires_on_switch() {
    check_delayed_branch_confirmation("/rewind", "/api/session/rewind", "session_id").await;
}

#[tokio::test]
async fn branch_filter_uses_one_slow_request_and_current_can_be_selected() {
    const BRANCHES: &str = "/api/session/branches?session_id=test-session";
    let gateway = FakeGateway::start_with_replies(HashMap::from([
        (BRANCHES, (200, r#"{"targets":[{"uuid":"abc-1","content":"abc first"},{"uuid":"current","content":"(current)"}]}"#)),
        ("/api/session/rewind", (200, r#"{"ok":true}"#)),
    ])).await;
    let release = gateway.pause(BRANCHES);
    let mut runner = Runner::connect(&gateway, test_app()).await;
    let intent = runner.branch_fetch("/rewind");
    runner.execute(intent).await;
    gateway.wait_request(BRANCHES).await;
    type_branch_command(&mut runner.app, " abc");
    assert!(runner.app.drain_intents().is_empty());
    let frame = runner.redraw().await;
    assert!(frame.contains("Loading branch targets"));
    runner.app.handle_key(key(KeyCode::Enter));
    assert_eq!(runner.app.input.text(), "/rewind abc");
    assert!(runner.app.drain_intents().is_empty());
    assert!(branch_writes(&gateway).is_empty());
    assert!(gateway.frames().is_empty());
    assert_eq!(branch_gets(&gateway, "test-session"), 1);

    release.notify_one();
    runner.receive().await;
    let frame = runner.redraw().await;
    assert!(frame.contains("abc first"));
    assert_eq!(runner.app.popup.active.selected_name(), Some("abc-1"));
    assert!(!frame.contains("(current)"));
    for _ in 0..3 {
        runner.app.handle_key(key(KeyCode::Backspace));
    }
    for code in [KeyCode::Down, KeyCode::Tab] {
        runner.app.handle_key(key(code));
    }
    assert_eq!(runner.app.input.text(), "/rewind current");
    assert!(runner.app.drain_intents().is_empty());
    runner.app.handle_key(key(KeyCode::Enter));
    runner.flush().await;
    assert_eq!(
        branch_writes(&gateway),
        [(
            "/api/session/rewind".into(),
            json!({"session_id":"test-session", "target_uuid":"current"})
        )]
    );
    assert_eq!(branch_gets(&gateway, "test-session"), 1);
    assert!(gateway.frames().is_empty());
}

#[tokio::test]
async fn unavailable_branch_picker_never_uses_unowned_rows_or_dispatches_while_waiting() {
    let gateway = branch_gateway().await;
    let mut runner = Runner::connect(&gateway, test_app()).await;
    runner.app.popup.cache.branches = vec![("stale".into(), "OLD UNOWNED ROW".into())];
    let intent = runner.branch_fetch("/fork");
    let frame = runner.redraw().await;
    assert!(!frame.contains("OLD UNOWNED ROW"));
    assert_eq!(runner.app.popup.active.selected_name(), None);
    runner.app.handle_key(key(KeyCode::Enter));
    assert!(runner.app.drain_intents().is_empty());

    switch_branch_session(&mut runner, "target", false).await;
    assert!(
        runner
            .redraw()
            .await
            .contains("Waiting for session history")
    );
    runner.app.handle_key(key(KeyCode::Enter));
    assert!(runner.app.drain_intents().is_empty());
    runner.app.reset_to_draft();
    assert!(!runner.app.popup.active.is_active());
    runner.execute(intent).await;
    let frame = runner.redraw().await;
    assert!(!frame.contains("OLD UNOWNED ROW") && !frame.contains("ALPHA"));
    assert_eq!(branch_gets(&gateway, "test-session"), 0);
    assert_eq!(branch_gets(&gateway, "target"), 0);
    assert!(branch_writes(&gateway).is_empty());
    assert!(gateway.frames().is_empty());
}

#[tokio::test]
async fn a_branch_reply_from_a_previous_session_or_opening_cannot_replace_current_rows() {
    for return_to_a in [false, true] {
        let gateway = branch_gateway().await;
        let mut runner = Runner::connect(&gateway, test_app()).await;
        let first = runner.branch_fetch("/fork");
        runner.execute(first).await;
        let old = wait_for_receipt(&mut runner.rx).await;
        close_branch_popup(&mut runner.app);
        switch_branch_session(&mut runner, "target", true).await;
        let (target, content) = if return_to_a {
            switch_branch_session(&mut runner, "test-session", true).await;
            ("current", "(current)")
        } else {
            ("b-1", "BRAVO")
        };
        let text = format!("/rewind {target}");
        let fresh = runner.branch_fetch(&text);
        runner.apply(old);
        let frame = runner.redraw().await;
        assert!(frame.contains("Loading branch targets"));
        assert!(!frame.contains("ALPHA"));
        runner.execute(fresh).await;
        runner.receive().await;
        assert!(runner.redraw().await.contains(content));
        assert_eq!(runner.app.popup.active.selected_name(), Some(target));
        assert!(branch_writes(&gateway).is_empty());
        assert!(gateway.frames().is_empty());
    }
}

fn branch_targets(session_id: Option<&str>, rows: &[(&str, &str)]) -> crate::protocol::WingEvent {
    use crate::protocol::{BranchTargetInfo, EventMeta, WingEvent};

    WingEvent::BranchTargets {
        targets: rows
            .iter()
            .map(|&(uuid, content)| BranchTargetInfo {
                uuid: uuid.into(),
                content: content.into(),
                role: "user".into(),
            })
            .collect(),
        meta: EventMeta {
            session_id: session_id.map(str::to_owned),
            created_at: String::new(),
            request_id: "fixture".into(),
        },
    }
}

#[tokio::test]
async fn only_the_open_session_accepts_pushed_branch_targets_and_the_get_cannot_overwrite_them() {
    let gateway = branch_gateway().await;
    let mut runner = Runner::connect(&gateway, test_app()).await;
    let intent = runner.branch_fetch("/fork");
    runner.execute(intent).await;
    let reply = wait_for_receipt(&mut runner.rx).await;
    for session in [Some("target"), None] {
        runner
            .app
            .handle_event(branch_targets(session, &[("ws-1", "PUSHED CANDIDATE")]));
        assert!(runner.redraw().await.contains("Loading branch targets"));
    }
    runner.app.handle_event(branch_targets(
        Some("test-session"),
        &[("ws-1", "PUSHED CANDIDATE")],
    ));
    assert!(runner.redraw().await.contains("PUSHED CANDIDATE"));
    runner.apply(reply);
    assert_eq!(runner.app.popup.active.selected_name(), Some("ws-1"));
    assert!(!runner.redraw().await.contains("ALPHA"));
    close_branch_popup(&mut runner.app);
    runner.app.handle_event(branch_targets(
        Some("test-session"),
        &[("ws-1", "PUSHED CANDIDATE")],
    ));
    assert!(!runner.redraw().await.contains("PUSHED CANDIDATE"));
    runner.open_branch("/fork", "a-1").await;
    assert_eq!(branch_gets(&gateway, "test-session"), 2);
    assert!(branch_writes(&gateway).is_empty());
    assert!(gateway.frames().is_empty());
}

#[tokio::test]
async fn branch_failure_is_visible_and_only_a_reopen_retries() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let query_count = AtomicUsize::new(0);
    let gateway = FakeGateway::start_with_session_handler(move |path, _| {
        assert_eq!(path, "/api/session/branches?session_id=target");
        match query_count.fetch_add(1, Ordering::SeqCst) {
            0 => Some((503, r#"{"detail":"branches unavailable"}"#.into())),
            1 => Some((200, r#"{"targets":[{"uuid":"b-1","content":"BRAVO"}]}"#.into())),
            _ => Some((200, r#"{"targets":[{"uuid":"b-1","content":"BRAVO"},{"uuid":"b-2","content":"NEW BRAVO"}]}"#.into())),
        }
    }).await;
    let mut runner = Runner::connect(
        &gateway,
        crate::app::App::new("target".into(), crate::config::AppConfig::default(), None),
    )
    .await;
    let intent = runner.branch_fetch("/rewind missing");
    runner.execute(intent).await;
    runner.receive().await;
    let frame = runner.redraw().await;
    assert!(frame.contains("Branch targets failed") && frame.contains("Esc and reopen to retry"));
    assert!(frame.contains("503"));
    runner.app.handle_key(key(KeyCode::Enter));
    assert_eq!(runner.app.input.text(), "/rewind missing");
    assert!(runner.app.drain_intents().is_empty());
    assert_eq!(branch_gets(&gateway, "target"), 1);
    close_branch_popup(&mut runner.app);
    runner.open_branch("/rewind", "b-1").await;
    assert!(runner.redraw().await.contains("BRAVO"));
    type_branch_command(&mut runner.app, " missing");
    runner.app.handle_key(key(KeyCode::Enter));
    assert!(runner.redraw().await.contains("No matching branch targets"));
    assert_eq!(branch_gets(&gateway, "target"), 2);
    close_branch_popup(&mut runner.app);
    runner.open_branch("/rewind b-2", "b-2").await;
    assert!(runner.redraw().await.contains("NEW BRAVO"));
    assert_eq!(branch_gets(&gateway, "target"), 3);
    assert!(branch_writes(&gateway).is_empty());
    assert!(gateway.frames().is_empty());
}

#[tokio::test]
async fn esc_drops_late_branch_success_and_failure_and_reopen_accepts_only_its_own_reply() {
    for replies in [
        HashMap::from([(
            "/api/session/branches?session_id=test-session",
            (
                200,
                r#"{"targets":[{"uuid":"old","content":"OLD CANDIDATE"}]}"#,
            ),
        )]),
        HashMap::from([(
            "/api/session/branches?session_id=test-session",
            (503, r#"{"detail":"late error"}"#),
        )]),
    ] {
        let gateway = FakeGateway::start_with_replies(replies).await;
        let mut runner = Runner::connect(&gateway, test_app()).await;
        let first = runner.branch_fetch("/fork");
        runner.execute(first).await;
        let old = wait_for_receipt(&mut runner.rx).await;
        let first_open = match &old.payload {
            crate::app::intent::FetchPayload::Branches { open_id, .. } => *open_id,
            _ => panic!("expected branch response"),
        };
        runner.app.handle_key(key(KeyCode::Esc));
        assert_eq!(runner.app.input.text(), "/fork");
        runner.apply(old);
        let closed = runner.redraw().await;
        assert!(!closed.contains("OLD CANDIDATE") && !closed.contains("Branch targets failed"));
        assert!(!runner.app.popup.active.is_active());
        assert!(runner.app.toast.is_none());
        runner.app.handle_key(key(KeyCode::Enter));
        let intents = runner.app.drain_intents();
        assert!(
            matches!(intents.as_slice(), [AppIntent::FetchBranches { session_id, open_id }]
            if session_id == "test-session" && *open_id != first_open)
        );
        assert_eq!(runner.app.input.text(), "/fork");
        assert!(runner.app.popup.active.is_active());
        assert!(runner.app.toast.is_none());
        runner.execute(intents.into_iter().next().unwrap()).await;
        runner.receive().await;
        assert_eq!(branch_gets(&gateway, "test-session"), 2);
        assert!(branch_writes(&gateway).is_empty());
        assert!(gateway.frames().is_empty());
    }
}

#[tokio::test]
async fn a_disconnected_branch_picker_shows_why_and_can_reopen_after_reconnect() {
    let gateway = branch_gateway().await;
    let mut runner = Runner::connect(&gateway, test_app()).await;
    let intent = runner.branch_fetch("/fork");
    runner.execute(intent).await;
    let reply = wait_for_receipt(&mut runner.rx).await;
    runner.app.set_connected(false);
    runner.apply(reply);
    let frame = runner.redraw().await;
    assert!(frame.contains("unavailable offline"));
    assert!(!frame.contains("ALPHA"));
    runner.app.handle_key(key(KeyCode::Enter));
    assert!(runner.app.drain_intents().is_empty());
    assert_eq!(branch_gets(&gateway, "test-session"), 1);
    close_branch_popup(&mut runner.app);
    runner.app.set_connected(true);
    runner.open_branch("/fork", "a-1").await;
    assert_eq!(branch_gets(&gateway, "test-session"), 2);
    assert!(branch_writes(&gateway).is_empty());
    assert!(gateway.frames().is_empty());
}

#[tokio::test]
async fn branch_query_without_transport_finishes_loading() {
    let gateway = branch_gateway().await;
    let mut runner = Runner::connect(&gateway, test_app()).await;
    let intent = runner.branch_fetch("/fork");
    runner.transport = None;
    runner.execute(intent).await;
    let frame = runner.redraw().await;
    assert!(frame.contains("Branch targets failed") && frame.contains("Gateway disconnected"));
    assert_eq!(branch_gets(&gateway, "test-session"), 0);
    assert!(branch_writes(&gateway).is_empty());
}

#[tokio::test]
async fn branch_updates_draw_before_the_next_confirmation() {
    for (command, path, session_key) in [
        ("/fork", "/api/session/fork", "source_session_id"),
        ("/rewind", "/api/session/rewind", "session_id"),
    ] {
        let gateway = branch_gateway().await;
        let mut runner = Runner::connect(&gateway, test_app()).await;
        let intent = runner.branch_fetch(command);
        runner.execute(intent).await;
        assert!(runner.redraw().await.contains("Loading branch targets"));
        runner.app.last_draw = std::time::Instant::now() + Duration::from_secs(1);
        runner.receive().await;
        runner.app.mark_dirty();
        assert!(
            runner.app.should_draw_now(),
            "{command}: first candidates need an immediate frame"
        );
        assert!(runner.redraw().await.contains("ALPHA"));
        runner.app.handle_key(key(KeyCode::Down));
        assert_eq!(runner.app.popup.active.selected_name(), Some("current"));
        runner.redraw().await;

        runner.app.update_popup();
        runner.app.handle_event(branch_targets(
            Some("test-session"),
            &[("a-1", "ALPHA"), ("current", "(current)")],
        ));
        assert_eq!(runner.app.popup.active.selected_name(), Some("current"));
        runner.app.should_draw_now();
        runner.app.handle_event(branch_targets(
            Some("test-session"),
            &[("a-2", "REPLACEMENT")],
        ));
        runner.app.mark_dirty();
        assert!(
            runner.app.should_draw_now(),
            "{command}: the replacement must be shown before Enter"
        );
        assert!(runner.redraw().await.contains("REPLACEMENT"));
        runner.app.handle_key(key(KeyCode::Enter));
        runner.flush().await;
        assert_eq!(
            branch_writes(&gateway),
            [(
                path.into(),
                json!({(session_key):"test-session", "target_uuid":"a-2"})
            )]
        );
        assert_eq!(branch_gets(&gateway, "test-session"), 1);
        assert!(gateway.frames().is_empty());
    }
}

#[tokio::test]
async fn branch_reply_during_the_model_picker_is_visible_after_esc() {
    const BRANCHES: &str = "/api/session/branches?session_id=test-session";
    for (status, body, expected) in [
        (
            503,
            r#"{"detail":"branches unavailable"}"#,
            "Esc and reopen to retry",
        ),
        (
            200,
            r#"{"targets":[{"uuid":"abc-1","content":"BRANCH READY"}]}"#,
            "BRANCH READY",
        ),
    ] {
        let gateway = FakeGateway::start_with_replies(HashMap::from([
            ("/api/models", (200, r#"{"providers":[{"provider":"fixture","models":[{"id":"fixture-id","name":"fixture-model"}]}]}"#)),
            (BRANCHES, (status, body)),
        ])).await;
        let release = gateway.pause(BRANCHES);
        let mut runner = Runner::connect(&gateway, test_app()).await;
        runner.command("/model").await;
        assert!(runner.app.model_panel.is_none());
        let intent = runner.branch_fetch("/fork abc");
        runner.execute(intent).await;
        gateway.wait_request(BRANCHES).await;
        runner.receive().await;
        assert!(runner.app.model_panel.is_some());
        release.notify_one();
        runner.receive().await;
        runner.app.handle_key(key(KeyCode::Esc));
        assert!(runner.app.model_panel.is_none());
        let frame = runner.redraw().await;
        assert!(frame.contains(expected), "missing {expected:?} in {frame}");
        assert!(!frame.contains("Loading branch targets"));
        assert_eq!(runner.app.input.text(), "/fork abc");
        assert_eq!(branch_gets(&gateway, "test-session"), 1);
        assert!(branch_writes(&gateway).is_empty());
        assert!(gateway.frames().is_empty());
    }
}

#[tokio::test]
async fn changing_branch_commands_starts_a_new_query_and_an_empty_reply_finishes_it() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let subsequent = AtomicBool::new(false);
    let gateway = FakeGateway::start_with_session_handler(move |path, _| {
        assert_eq!(path, "/api/session/branches?session_id=test-session");
        let body = if subsequent.swap(true, Ordering::SeqCst) {
            r#"{"targets":[]}"#
        } else {
            r#"{"targets":[{"uuid":"old","content":"PREVIOUS OPENING"}]}"#
        };
        Some((200, body.into()))
    })
    .await;
    let mut runner = Runner::connect(&gateway, test_app()).await;
    let intent = runner.branch_fetch("/fork");
    runner.execute(intent).await;
    let old = wait_for_receipt(&mut runner.rx).await;
    runner.app.input.set_text("/rewind");
    runner.app.update_popup_from_input();
    runner.apply(old);
    let frame = runner.redraw().await;
    assert!(frame.contains("Loading branch targets"));
    assert!(!frame.contains("PREVIOUS OPENING"));
    runner.receive().await;
    type_branch_command(&mut runner.app, " a");
    runner.app.handle_key(key(KeyCode::Enter));
    assert!(runner.app.drain_intents().is_empty());
    assert!(runner.redraw().await.contains("No matching branch targets"));
    assert_eq!(branch_gets(&gateway, "test-session"), 2);
    assert!(branch_writes(&gateway).is_empty());
    assert!(gateway.frames().is_empty());
}
