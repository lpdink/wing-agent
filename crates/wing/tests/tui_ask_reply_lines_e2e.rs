//! Exercise question boundaries in the panel, settlement, and the real TUI reply.

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use wing::config::ThemePalette;
use wing::protocol::{AskEndState, AskOption, AskQuestion};
use wing::shared::panels::ask::{AskPanel, PanelAction, UNANSWERED_PLACEHOLDER};
use wing::ui::cells::ask_msg::AskMessage;

fn question(header: &str, text: &str, labels: &[&str]) -> AskQuestion {
    AskQuestion {
        id: text.to_owned(),
        header: header.to_owned(),
        question: text.to_owned(),
        multi_select: false,
        options: labels
            .iter()
            .map(|label| AskOption {
                label: (*label).to_owned(),
                description: String::new(),
            })
            .collect(),
    }
}

fn key(panel: &mut AskPanel, code: KeyCode) -> PanelAction {
    panel.handle_key(KeyEvent::new(code, KeyModifiers::NONE))
}

#[test]
fn each_reply_line_stays_with_its_question_at_settlement() {
    for count in 2..=4 {
        for changed_index in 0..count {
            let entries = [
                ("Memo", "Summary", "notes"),
                ("Target", "Destination", "prod"),
                ("Audit", "AuditTrail", "log"),
                ("Mode", "Execution", "dry"),
            ];
            let entries = entries[..count - 1].iter().chain(&entries[3..]);
            let mut questions: Vec<_> = entries
                .clone()
                .map(|&(header, text, label)| question(header, text, &[label]))
                .collect();
            let mut expected: Vec<_> = entries.map(|&(_, _, label)| label.to_owned()).collect();
            questions[changed_index].options[0]
                .label
                .push_str("\r\n\nfast, safe");
            expected[changed_index].push_str("  fast, safe");
            let expected_wire = questions
                .iter()
                .zip(&expected)
                .map(|(q, answer)| format!("{}: {answer}", q.header))
                .collect::<Vec<_>>()
                .join("\n");
            let mut panel = AskPanel::new("tc-lines".into(), questions);
            for _ in 0..count {
                assert_eq!(key(&mut panel, KeyCode::Enter), PanelAction::None);
            }
            let PanelAction::Reply(reply) = key(&mut panel, KeyCode::Enter) else {
                panic!("confirmation did not submit");
            };
            assert_eq!(reply, expected_wire);
            let local = AskMessage::new(panel.clone()).to_lines(&ThemePalette::default(), 100);
            panel.settle(AskEndState::Answered, Some(reply));
            let settled = AskMessage::new(panel).to_lines(&ThemePalette::default(), 100);
            assert_eq!(settled, local);
            let answers: Vec<_> = settled
                .iter()
                .map(ToString::to_string)
                .filter_map(|line| line.strip_prefix("  → ").map(str::to_owned))
                .collect();
            assert_eq!(answers, expected);
        }
    }
}

#[test]
fn multiline_id_uses_no_prefix_and_commas_and_spaces_stay_in_order() {
    let mut first = question("", "Fallback\nID", &["  two,\r\n parts  ", "last"]);
    first.multi_select = true;
    let mut panel = AskPanel::new(
        "tc-lines".into(),
        vec![first, question("Mode", "Mode", &[])],
    );
    key(&mut panel, KeyCode::Down);
    key(&mut panel, KeyCode::Tab);
    key(&mut panel, KeyCode::Up);
    key(&mut panel, KeyCode::Tab);
    key(&mut panel, KeyCode::Up);
    let draft = "  café\u{2028} paths: a, b  ";
    panel.insert_paste(draft);
    key(&mut panel, KeyCode::Left);
    let cursor = panel.states[0].edit_cursor;
    key(&mut panel, KeyCode::Enter);
    assert_eq!(panel.states[0].custom.as_deref(), Some(draft));
    assert_eq!(panel.states[0].draft, draft);
    assert_eq!(panel.states[0].edit_cursor, cursor);
    assert_eq!(panel.unanswered_headers(), ["Mode"]);
    assert_eq!(
        panel.build_response(),
        format!("  two,  parts  , last,   café  paths: a, b  \nMode: {UNANSWERED_PLACEHOLDER}")
    );
}

#[test]
fn blank_custom_input_agrees_with_the_confirmation_warning() {
    let mut first = question("Target", "Destination", &["prod"]);
    first.multi_select = true;
    let mut panel = AskPanel::new(
        "tc-lines".into(),
        vec![first, question("Mode", "Mode", &[])],
    );
    key(&mut panel, KeyCode::Down);
    panel.insert_paste("\u{1d} \u{1e}");
    key(&mut panel, KeyCode::Enter);
    panel.insert_paste("\u{1c}");
    key(&mut panel, KeyCode::Enter);
    assert!(panel.on_confirm_page());
    assert_eq!(panel.unanswered_headers(), ["Target", "Mode"]);
    let confirm_page = AskMessage::new(panel.clone()).to_lines(&ThemePalette::default(), 100);
    assert!(
        confirm_page.iter().any(|line| line
            .to_string()
            .contains("Unanswered: Target, Mode — they will be sent as \"(user did not answer)\""))
    );
    assert_eq!(
        panel.build_response(),
        format!("Target: {UNANSWERED_PLACEHOLDER}\nMode: {UNANSWERED_PLACEHOLDER}")
    );
    key(&mut panel, KeyCode::Right);
    key(&mut panel, KeyCode::Up);
    key(&mut panel, KeyCode::Tab);
    assert_eq!(panel.unanswered_headers(), ["Mode"]);
    assert_eq!(
        panel.build_response(),
        format!("Target: prod\nMode: {UNANSWERED_PLACEHOLDER}")
    );
}

#[test]
fn original_line_breaks_fold_but_pasted_crlf_keeps_two_spaces() {
    for separator in [
        "\n", "\r", "\r\n", "\u{b}", "\u{c}", "\u{1c}", "\u{1d}", "\u{1e}", "\u{85}", "\u{2028}",
        "\u{2029}",
    ] {
        let label = format!("a{separator}b");
        let mut panel = AskPanel::new(
            "tc-lines".into(),
            vec![
                question("Me\nmo", "Summary", &[&label]),
                question("Target", "ID\n2", &[]),
            ],
        );
        key(&mut panel, KeyCode::Enter);
        panel.insert_paste("a\r\nb\u{1f}c");
        key(&mut panel, KeyCode::Enter);
        assert_eq!(panel.states[1].draft, "a  b\u{1f}c");
        assert_eq!(
            panel.build_response(),
            "a b\nTarget: a  b\u{1f}c",
            "{separator:?}"
        );
    }
}

#[test]
fn blank_bare_fields_keep_the_first_and_last_question_positions() {
    let mut panel = AskPanel::new(
        "tc-lines".into(),
        vec![
            question("Me\nmo", "Summary", &[]),
            question("Target", "Destination", &["prod"]),
            question("Mo\nde", "Execution", &["\u{1d}"]),
        ],
    );
    panel.insert_paste(" \u{1f} ");
    for _ in 0..3 {
        assert_eq!(key(&mut panel, KeyCode::Enter), PanelAction::None);
    }
    assert_eq!(panel.unanswered_headers(), ["Me\nmo", "Mo\nde"]);
    assert_eq!(
        panel.build_response(),
        format!("{UNANSWERED_PLACEHOLDER}\nTarget: prod\n{UNANSWERED_PLACEHOLDER}")
    );
}

#[test]
fn only_a_bare_first_slash_answer_needs_a_space_to_reach_the_tool() {
    let mut panel = AskPanel::new(
        "tc-lines".into(),
        vec![
            question("Me\nmo", "Summary", &["/plan v1"]),
            question("Mo\nde", "Execution", &["/dry"]),
        ],
    );
    for _ in 0..2 {
        key(&mut panel, KeyCode::Enter);
    }
    assert_eq!(panel.answer_value(0).as_deref(), Some("/plan v1"));
    assert_eq!(panel.build_response(), " /plan v1\n/dry");
    panel.questions[0].header = "Memo".into();
    assert_eq!(panel.build_response(), "Memo: /plan v1\n/dry");
}

#[test]
fn single_question_keeps_its_multiline_reply_and_history() {
    let label = "Linux\nx86_64, ARM";
    let mut panel = AskPanel::new(
        "tc-lines".into(),
        vec![question("Platform", "Which platform?", &[label])],
    );
    assert_eq!(key(&mut panel, KeyCode::Enter), PanelAction::None);
    assert_eq!(panel.answer_value(0).as_deref(), Some(label));
    let PanelAction::Reply(reply) = key(&mut panel, KeyCode::Enter) else {
        panic!("confirmation did not submit");
    };
    assert_eq!(reply, "Platform: Linux\nx86_64, ARM");
    panel.settle(AskEndState::Answered, Some(reply));
    let answers: Vec<_> = AskMessage::new(panel)
        .to_lines(&ThemePalette::default(), 100)
        .iter()
        .map(ToString::to_string)
        .filter_map(|line| line.strip_prefix("  → ").map(str::to_owned))
        .collect();
    assert_eq!(answers, ["Linux", "x86_64, ARM"]);
}

#[cfg(unix)]
mod common;

#[cfg(unix)]
mod terminal {
    use super::question;
    use crate::common::e2e::{
        read_request, request_path, send_json, start_fake_gateway, upgrade_websocket, wing_command,
    };
    use crate::common::pty::{openpty_pair, read_written, write_all};
    use futures_util::{SinkExt, StreamExt};
    use serde_json::{Value, json};
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
    use std::path::PathBuf;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;
    use tokio::net::TcpStream;
    use tokio::sync::mpsc::{self, UnboundedReceiver, UnboundedSender};
    use tokio_tungstenite::tungstenite::Message;
    use wing::shared::panels::ask::ASK_CANCEL_CONTENT;

    const SESSION: &str = "20260102-030405-a1b2c3d4";
    const CALL: &str = "tc-contract-1";
    const SCREEN_TIMEOUT: Duration = Duration::from_secs(10);
    const SEND_TIMEOUT: Duration = Duration::from_secs(5);
    const QUIET_WINDOW: Duration = Duration::from_millis(100);

    #[derive(Clone)]
    struct Gateway {
        ask: Value,
        replay: bool,
        frames: UnboundedSender<Value>,
        ws_frames: Arc<Mutex<Option<UnboundedReceiver<Value>>>>,
        replies: UnboundedSender<Value>,
    }

    async fn handle_connection(mut stream: TcpStream, gateway: Gateway) {
        let mut buffer = Vec::new();
        while let Some((head, body)) = read_request(&mut stream, &mut buffer).await {
            let path = request_path(&head);
            if path == "/ws" {
                let mut ws = upgrade_websocket(stream, &head).await.unwrap();
                let mut frames = gateway.ws_frames.lock().unwrap().take().unwrap();
                ws.send(text(json!({
                    "type": "connected", "client_id": "fixture", "session_list_watch": 1,
                    "session_list_token": "synthetic"
                })))
                .await
                .unwrap();
                loop {
                    tokio::select! {
                        Some(frame) = frames.recv() => {
                            if ws.send(text(frame)).await.is_err() {
                                return;
                            }
                        }
                        incoming = ws.next() => match incoming {
                            Some(Ok(Message::Text(reply))) => {
                                gateway.replies.send(serde_json::from_str(&reply).unwrap()).unwrap();
                            }
                            Some(Ok(Message::Close(_))) | Some(Err(_)) | None => return,
                            _ => {}
                        }
                    }
                }
            }
            let response = match path {
                "/api/settings/status" => json!({
                    "valid": true, "setup_mode": false, "problems": [], "fingerprint": "fixture"
                }),
                "/api/commands" => json!({"commands": []}),
                "/api/agent/resolve" => serde_json::from_str(include_str!(
                    "../../wing-api-client/tests/fixtures/resolved_agent_v2.json"
                ))
                .unwrap(),
                "/api/session/list/subscribe" => {
                    let fixture: Value = serde_json::from_str(include_str!(
                        "../../wing-api-client/tests/fixtures/session_list_wire.json"
                    ))
                    .unwrap();
                    let mut snapshot: Value =
                        serde_json::from_str(fixture["snapshot"].as_str().unwrap()).unwrap();
                    snapshot["sessions"].as_array_mut().unwrap().truncate(1);
                    let request: Value = serde_json::from_slice(&body).unwrap();
                    snapshot["generation"] = request["generation"].clone();
                    snapshot
                }
                "/api/session/resume" => json!({"session_id": SESSION, "template_name": "default"}),
                "/api/session/info" => json!({
                    "model": "synthetic", "api_url": "", "tools": [], "total_tokens": 0,
                    "context_window_tokens": 8000, "thinking": false, "yolo": false,
                    "status": "waiting", "context_stats": {"message_count": 0, "total_tokens": 0}
                }),
                "/api/session/subscribe" => {
                    let request: Value = serde_json::from_slice(&body).unwrap();
                    assert_eq!(request["session_id"], SESSION);
                    let events = if gateway.replay {
                        vec![&gateway.ask]
                    } else {
                        vec![]
                    };
                    gateway.frames.send(json!({
                        "type": "sync_session", "session_id": SESSION,
                        "created_at": gateway.ask["created_at"], "request_id": gateway.ask["request_id"],
                        "status": if gateway.replay { "waiting" } else { "working" },
                        "messages": [{"role": "user", "content": "SnapshotReady94", "uuid": null}],
                        "pending_user_messages": [], "events": events,
                    })).unwrap();
                    json!({"ok": true})
                }
                _ => panic!("unexpected request: {path}"),
            };
            if send_json(&mut stream, &response.to_string()).await.is_err() {
                return;
            }
        }
    }

    fn text(value: Value) -> Message {
        Message::Text(value.to_string().into())
    }

    fn terminal_pair() -> (OwnedFd, OwnedFd) {
        let (master, slave) = openpty_pair();
        // Both openpty descriptors are owned here and kept out of the child except via stdio.
        unsafe {
            let master = OwnedFd::from_raw_fd(master);
            let slave = OwnedFd::from_raw_fd(slave);
            for fd in [&master, &slave] {
                assert_eq!(
                    libc::fcntl(fd.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC),
                    0
                );
            }
            let size = libc::winsize {
                ws_row: 36,
                ws_col: 110,
                ws_xpixel: 0,
                ws_ypixel: 0,
            };
            assert_eq!(libc::ioctl(slave.as_raw_fd(), libc::TIOCSWINSZ, &size), 0);
            (master, slave)
        }
    }

    fn wait_for_screen(fd: RawFd, marker: &str) {
        let has_marker = |buf: &[u8]| buf.windows(marker.len()).any(|w| w == marker.as_bytes());
        let output = read_written(fd, SCREEN_TIMEOUT, has_marker);
        assert!(
            has_marker(&output),
            "missing {marker:?} in terminal output ({} bytes, last 512: {:?})",
            output.len(),
            String::from_utf8_lossy(&output[output.len().saturating_sub(512)..])
        );
    }

    struct TestHome(PathBuf);

    impl Drop for TestHome {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    struct Case {
        name: &'static str,
        header: &'static str,
        labels: &'static [&'static str],
        first_keys: &'static [u8],
        replay: bool,
        multi_select: bool,
        cancel: bool,
        expected: &'static str,
    }

    async fn expect_quiet(replies: &mut UnboundedReceiver<Value>, when: &str) {
        let result = tokio::time::timeout(QUIET_WINDOW, replies.recv()).await;
        assert!(
            result.is_err(),
            "unexpected WebSocket frame {when}: {result:?}"
        );
    }

    async fn check(case: Case) {
        let mut first = question(case.header, "Alpha94", case.labels);
        first.multi_select = case.multi_select;
        let mut ask = include_str!("fixtures/wire_events.jsonl")
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .find(|event| event["type"] == "ask")
            .unwrap();
        assert_eq!(ask["session_id"], SESSION);
        assert_eq!(ask["tool_call_id"], CALL);
        ask["questions"] = json!([
            first,
            question("Target", "Beta94", &["dev", "prod"]),
            question("Mode", "Gamma94", &["dry", "apply"]),
        ]);
        let (frames, ws_frames) = mpsc::unbounded_channel();
        let (reply_sender, mut replies) = mpsc::unbounded_channel();
        let (home, port) = start_fake_gateway(
            "wing-ask-lines",
            case.name,
            Gateway {
                ask: ask.clone(),
                replay: case.replay,
                frames: frames.clone(),
                ws_frames: Arc::new(Mutex::new(Some(ws_frames))),
                replies: reply_sender,
            },
            handle_connection,
        )
        .await;
        let home = TestHome(home);
        std::fs::create_dir(home.0.join("tui")).unwrap();
        std::fs::write(
            home.0.join("tui/config.yaml"),
            "rendering:\n  images: off\n",
        )
        .unwrap();
        let (master, slave) = terminal_pair();
        let mut command = wing_command(
            &["tui", "--host", "127.0.0.1", "--port", &port.to_string()],
            &home.0,
        );
        command
            .env_clear()
            .env("HOME", &home.0)
            .env("WING_HOME", &home.0)
            .env("TMPDIR", &home.0)
            .env("TERM", "xterm-256color")
            .env("TOKIO_WORKER_THREADS", "2")
            .env("WING_GATEWAY_CMD", "/nonexistent")
            .current_dir(&home.0);
        // Keep the child independent of the test runner's controlling terminal.
        unsafe {
            command.pre_exec(|| {
                if libc::setsid() < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let mut child = command
            .stdin(slave.try_clone().unwrap())
            .stdout(slave)
            .spawn()
            .unwrap();
        let master = tokio::task::spawn_blocking(move || {
            let fd = master.as_raw_fd();
            wait_for_screen(fd, "\x1b[?25h");
            write_all(fd, b"/session ");
            wait_for_screen(fd, "contract-active");
            write_all(fd, b"\r");
            if !case.replay {
                wait_for_screen(fd, "SnapshotReady94");
                frames.send(ask).unwrap();
            }
            wait_for_screen(fd, "Alpha94");
            write_all(fd, case.first_keys);
            wait_for_screen(fd, "Beta94");
            write_all(fd, b"\x1b[B\r");
            wait_for_screen(fd, "Gamma94");
            write_all(fd, b"\r");
            wait_for_screen(fd, "Submit your answers?");
            master
        })
        .await
        .unwrap();
        expect_quiet(&mut replies, "before confirmation").await;
        let confirm = if case.cancel {
            b"\x1b[B\r".as_slice()
        } else {
            b"\r"
        };
        write_all(master.as_raw_fd(), confirm);
        let reply = tokio::time::timeout(SEND_TIMEOUT, replies.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(
            reply["request_id"]
                .as_str()
                .is_some_and(|id| !id.is_empty())
        );
        assert_eq!(reply["session_id"], SESSION);
        assert_eq!(reply["tool_call_id"], CALL);
        assert_eq!(reply["content"], case.expected, "{}", case.name);
        expect_quiet(&mut replies, "after confirmation").await;
        child.kill().await.unwrap();
    }

    #[tokio::test]
    async fn real_tui_sends_one_aligned_reply_for_live_and_replayed_questions() {
        for case in [
            Case {
                name: "live-option",
                header: "Memo",
                labels: &["Linux\nx86_64", "Mac"],
                first_keys: b"\r",
                replay: false,
                multi_select: false,
                cancel: false,
                expected: "Memo: Linux x86_64\nTarget: prod\nMode: dry",
            },
            Case {
                name: "live-paste",
                header: "Memo",
                labels: &[],
                first_keys: "\x1b[200~note\u{2028}Target: staging\x1b[201~\r".as_bytes(),
                replay: false,
                multi_select: false,
                cancel: false,
                expected: "Memo: note Target: staging\nTarget: prod\nMode: dry",
            },
            Case {
                name: "replay-multi",
                header: "Memo",
                labels: &["note\r\nTarget: staging", "log"],
                first_keys: b" \x1b[B \r",
                replay: true,
                multi_select: true,
                cancel: false,
                expected: "Memo: note Target: staging, log\nTarget: prod\nMode: dry",
            },
            Case {
                name: "bare-slash-option",
                header: "Me\nmo",
                labels: &["/plan v1", "other"],
                first_keys: b"\r",
                replay: false,
                multi_select: false,
                cancel: false,
                expected: " /plan v1\nTarget: prod\nMode: dry",
            },
            Case {
                name: "cancel",
                header: "Memo",
                labels: &["Linux\nx86_64", "Mac"],
                first_keys: b"\r",
                replay: false,
                multi_select: false,
                cancel: true,
                expected: ASK_CANCEL_CONTENT,
            },
        ] {
            check(case).await;
        }
    }
}
