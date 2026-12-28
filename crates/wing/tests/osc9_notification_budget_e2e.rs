//! Verify the real TUI's OSC 9 frames on a PTY against a fake loopback gateway.

#![cfg(unix)]

#[allow(dead_code)]
#[path = "common/e2e.rs"]
mod e2e;
#[allow(dead_code)]
#[path = "common/pty.rs"]
mod pty;

use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::net::TcpStream;
use tokio::sync::{Notify, broadcast, mpsc};
use tokio::time::timeout;
use tokio_tungstenite::tungstenite::Message;
use wing::util::program_status::{self, BlockKind, State};

use e2e::{
    read_request, request_path, send_connected, send_json, start_fake_gateway, upgrade_websocket,
    wing_command,
};
use pty::{openpty_pair, read_written, write_all};

const SESSION_ID: &str = "20260102-030405-a1b2c3d4";
const DEADLINE: Duration = Duration::from_secs(10);
const OSC9: &[u8] = b"\x1b]9;";
const OSC7501: &[u8] = b"\x1b]7501;";
const ST: &[u8] = b"\x1b\\";
const QUESTION_TAIL: &str = "OscBudgetQuestionTail";

#[derive(Clone)]
struct Gateway {
    events: broadcast::Sender<Value>,
    requests: mpsc::UnboundedSender<Value>,
    ws_drained: Arc<Notify>,
}

async fn handle_connection(mut stream: TcpStream, gateway: Gateway) {
    let mut buffer = Vec::new();
    while let Some((head, body)) = read_request(&mut stream, &mut buffer).await {
        let response = match request_path(&head) {
            "/ws" => {
                let mut events = gateway.events.subscribe();
                let mut ws = upgrade_websocket(stream, &head).await.unwrap();
                send_connected(&mut ws, "osc9-test").await.unwrap();
                loop {
                    tokio::select! {
                        event = events.recv() => {
                            if ws.send(Message::Text(event.unwrap().to_string().into())).await.is_err() {
                                return;
                            }
                        }
                        incoming = ws.next() => match incoming {
                            Some(Ok(Message::Text(text))) => {
                                gateway.requests.send(serde_json::from_str(&text).unwrap()).unwrap();
                            }
                            Some(Ok(Message::Ping(data))) => {
                                if ws.send(Message::Pong(data)).await.is_err() {
                                    return;
                                }
                            }
                            Some(Ok(Message::Pong(_))) => {}
                            _ => {
                                gateway.ws_drained.notify_one();
                                return;
                            }
                        },
                    }
                }
            }
            "/api/health" => {
                r#"{"service":"wing-gateway","status":"ok","version":"test","uptime":1}"#.into()
            }
            "/api/settings/status" => {
                r#"{"valid":true,"setup_mode":false,"fingerprint":"fixture","problems":[]}"#.into()
            }
            "/api/commands" => r#"{"commands":[]}"#.into(),
            "/api/agent/resolve" => {
                include_str!("../../wing-api-client/tests/fixtures/resolved_agent_v2.json").into()
            }
            "/api/session/create" => {
                json!({"session_id": SESSION_ID, "template_name": "default", "backend": "file"})
                    .to_string()
            }
            "/api/session/subscribe" => {
                let request: Value = serde_json::from_slice(&body).unwrap();
                assert_eq!(request["session_id"], SESSION_ID);
                let mut snapshot = fixture("sync_session");
                for key in [
                    "messages",
                    "uncommitted_tools",
                    "events",
                    "pending_user_messages",
                ] {
                    snapshot[key] = json!([]);
                }
                snapshot["uncommitted"] = Value::Null;
                snapshot["status"] = json!("idle");
                gateway.events.send(snapshot).unwrap();
                String::new()
            }
            "/api/session/send" => {
                let request: Value = serde_json::from_slice(&body).unwrap();
                let response = json!({"ok": true, "request_id": request["request_id"]});
                gateway.requests.send(request).unwrap();
                response.to_string()
            }
            "/api/session/info" => "{}".into(),
            path => panic!("unexpected fake gateway request: {path}"),
        };
        if send_json(&mut stream, &response).await.is_err() {
            return;
        }
    }
}

fn fixture(kind: &str) -> Value {
    include_str!("fixtures/wire_events.jsonl")
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .find(|event| {
            event["type"] == kind
                && event["session_id"] == SESSION_ID
                && event["error_code"].is_null()
        })
        .unwrap_or_else(|| panic!("missing {kind} fixture"))
}

struct ScratchHome(PathBuf);

impl Drop for ScratchHome {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct Terminal {
    master: OwnedFd,
    output: Vec<u8>,
}

impl Terminal {
    fn open() -> (Self, OwnedFd) {
        let (master, slave) = openpty_pair();
        let (master, slave) =
            unsafe { (OwnedFd::from_raw_fd(master), OwnedFd::from_raw_fd(slave)) };
        unsafe {
            assert_eq!(
                libc::fcntl(master.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC),
                0
            );
            let size = libc::winsize {
                ws_row: 30,
                ws_col: 100,
                ws_xpixel: 0,
                ws_ypixel: 0,
            };
            assert_eq!(libc::ioctl(slave.as_raw_fd(), libc::TIOCSWINSZ, &size), 0);
        }
        (
            Self {
                master,
                output: Vec::new(),
            },
            slave,
        )
    }

    fn write(&self, bytes: &[u8]) {
        write_all(self.master.as_raw_fd(), bytes);
    }

    fn read_until(&mut self, label: &str, found: impl Fn(&[u8]) -> bool) {
        let next = read_written(self.master.as_raw_fd(), DEADLINE, &found);
        assert!(
            found(&next),
            "missing {label}: {}",
            String::from_utf8_lossy(&next)
        );
        self.output.extend(next);
    }

    fn read_marker(&mut self, marker: &[u8]) {
        self.read_until(&String::from_utf8_lossy(marker), |bytes| {
            contains(bytes, marker)
        });
    }
}

fn contains(bytes: &[u8], marker: &[u8]) -> bool {
    bytes.windows(marker.len()).any(|window| window == marker)
}

fn frames<'a>(mut bytes: &'a [u8], prefix: &[u8], end: &[u8]) -> Vec<&'a str> {
    let mut bodies = Vec::new();
    while let Some(start) = bytes
        .windows(prefix.len())
        .position(|window| window == prefix)
    {
        let body = &bytes[start + prefix.len()..];
        let stop = body
            .windows(end.len())
            .position(|window| window == end)
            .expect("unterminated OSC frame");
        bodies.push(std::str::from_utf8(&body[..stop]).expect("OSC body must be valid UTF-8"));
        bytes = &body[stop + end.len()..];
    }
    bodies
}

struct Case<'a> {
    name: &'a str,
    kind: &'a str,
    text: String,
    focused: bool,
    notification: Option<String>,
}

impl<'a> Case<'a> {
    fn new(name: &'a str, kind: &'a str, text: String, notification: String) -> Self {
        Self {
            name,
            kind,
            text,
            focused: false,
            notification: Some(notification),
        }
    }

    fn without_notification(name: &'a str, kind: &'a str, text: String, focused: bool) -> Self {
        Self {
            name,
            kind,
            text,
            focused,
            notification: None,
        }
    }

    fn event(&self, request_id: &str) -> Value {
        let mut event = fixture(self.kind);
        event["request_id"] = json!(request_id);
        match self.kind {
            "ask" => event["questions"][0]["question"] = json!(self.text),
            "turn_result" => event["result"] = json!(self.text),
            _ => event["message"] = json!(self.text),
        }
        event
    }
}

async fn receive_request(requests: &mut mpsc::UnboundedReceiver<Value>) -> Value {
    timeout(DEADLINE, requests.recv())
        .await
        .expect("timed out waiting for TUI request")
        .unwrap()
}

async fn capture(case: &Case<'_>) -> Vec<String> {
    let (events, _) = broadcast::channel(16);
    let (requests, mut inbound) = mpsc::unbounded_channel();
    let ws_drained = Arc::new(Notify::new());
    let (home, port) = start_fake_gateway(
        "wing-osc9",
        case.name,
        Gateway {
            events: events.clone(),
            requests,
            ws_drained: Arc::clone(&ws_drained),
        },
        handle_connection,
    )
    .await;
    let home = ScratchHome(home);
    std::fs::create_dir(home.0.join("tui")).unwrap();
    std::fs::write(
        home.0.join("tui/config.yaml"),
        "rendering:\n  images: off\n",
    )
    .unwrap();
    let (mut terminal, slave) = Terminal::open();
    let mut command = wing_command(
        &["tui", "--host", "127.0.0.1", "--port", &port.to_string()],
        &home.0,
    );
    command
        .env_clear()
        .env("HOME", &home.0)
        .env("WING_HOME", &home.0)
        .env("TERM", "xterm-256color")
        .env("PATH", "/usr/bin:/bin")
        .current_dir(&home.0)
        .stdin(slave.try_clone().unwrap())
        .stdout(slave);
    unsafe {
        command.as_std_mut().pre_exec(|| {
            if libc::setsid() < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let child = command.spawn().unwrap();
    terminal.read_marker(b"\x1b[?25h");
    // The prompt request confirms the preceding focus event was processed before we publish the notification event.
    if case.focused {
        terminal.write(b"probe\r");
    } else {
        terminal.write(b"\x1b[Oprobe\r");
    }
    let prompt = receive_request(&mut inbound).await;
    assert_eq!(prompt["session_id"], SESSION_ID);
    assert_eq!(prompt["content"], "probe");
    let request_id = prompt["request_id"].as_str().unwrap();
    let mut committed = fixture("user_message_committed");
    committed["request_id"] = json!(request_id);
    committed["origin_request_ids"] = json!([request_id]);
    committed["content"] = json!("probe");
    committed["media"] = json!([]);
    events.send(committed).unwrap();
    let mut started = fixture("turn_started");
    started["request_id"] = json!(request_id);
    events.send(started).unwrap();
    terminal.read_marker(program_status::format(State::Working, None).as_bytes());

    let event = case.event(if case.kind == "error" {
        "turn-error"
    } else {
        request_id
    });
    events.send(event.clone()).unwrap();
    let state = match case.kind {
        "ask" => b"state=blocked:kind=question".as_slice(),
        "error" => b"state=error".as_slice(),
        "turn_result" => b"state=done".as_slice(),
        _ => {
            events.send(fixture("done")).unwrap();
            b"state=idle".as_slice()
        }
    };
    terminal.read_until(case.name, |bytes| {
        let mut record = OSC7501.to_vec();
        record.extend_from_slice(state);
        bytes
            .windows(record.len())
            .position(|window| window == record)
            .is_some_and(|start| contains(&bytes[start + record.len()..], ST))
    });

    if case.kind == "ask" {
        terminal.write(b"\r\r");
        let answer = receive_request(&mut inbound).await;
        assert_eq!(answer["session_id"], SESSION_ID);
        assert_eq!(answer["tool_call_id"], event["tool_call_id"]);
        assert_eq!(answer["content"], "Confirm: yes");
        if case.text.ends_with(QUESTION_TAIL) {
            terminal.read_marker(QUESTION_TAIL.as_bytes());
        }
        let mut settled = fixture("ask_settled");
        settled["request_id"] = json!(request_id);
        settled["questions"] = event["questions"].clone();
        settled["answer"] = answer["content"].clone();
        events.send(settled).unwrap();
        events.send(fixture("done")).unwrap();
        terminal.read_marker(program_status::format(State::Idle, None).as_bytes());
    }

    terminal.write(b"\x03\x03");
    terminal.read_marker(b"\x1b[?1049l");
    let output = timeout(DEADLINE, child.wait_with_output())
        .await
        .expect("TUI did not exit")
        .unwrap();
    assert!(
        output.status.success(),
        "{case_name}: {output:?}",
        case_name = case.name
    );
    timeout(DEADLINE, ws_drained.notified())
        .await
        .expect("fake gateway did not finish reading the TUI WebSocket");
    assert!(
        inbound.try_recv().is_err(),
        "{0}: sent an unexpected extra request",
        case.name
    );

    let state = match case.kind {
        "ask" => Some(State::Blocked(BlockKind::Question)),
        "error" => Some(State::Error),
        _ => None,
    };
    if let Some(state) = state.filter(|_| case.text.len() > 2048) {
        let bytes = case.text.floor_char_boundary(2048);
        let expected_frame = program_status::format(state, Some(&case.text[..bytes]));
        let expected_body = &expected_frame[OSC7501.len()..expected_frame.len() - ST.len()];
        let reports = frames(&terminal.output, OSC7501, ST);
        let report = reports
            .iter()
            .find(|body| **body == expected_body)
            .expect("independent OSC 7501 status body");
        let encoded = report.split_once(":msg=").unwrap().1;
        let padding = encoded.len() - encoded.trim_end_matches('=').len();
        assert_eq!(
            encoded.len() / 4 * 3 - padding,
            bytes,
            "{} decoded status bytes",
            case.name
        );
    }

    frames(&terminal.output, OSC9, b"\x07")
        .into_iter()
        .map(str::to_owned)
        .collect()
}

#[test]
#[allow(clippy::print_stderr)]
fn notifications_preserve_the_terminal_budget_without_shortening_ask_or_status() {
    let question = "问".repeat(800);
    let error = "E".repeat(4096);
    let cjk_preview = format!("{}…", "问".repeat(82));
    let stats = "3 turns · 1s · 165 tokens\n";
    let result_preview = format!("{stats}{}…", "R".repeat(250 - stats.len() - 3));
    let cases = [
        Case::new("long-ask", "ask", question.clone(), cjk_preview.clone()),
        Case::new("cjk-boundary", "ask", "问".repeat(84), cjk_preview.clone()),
        Case::new(
            "long-error",
            "error",
            error.clone(),
            format!("{}…", "E".repeat(247)),
        ),
        Case::new("exact-budget", "error", "A".repeat(250), "A".repeat(250)),
        Case::new(
            "one-over",
            "error",
            "A".repeat(251),
            format!("{}…", "A".repeat(247)),
        ),
        Case::new(
            "emoji-boundary",
            "error",
            format!("{}😀z", "A".repeat(246)),
            format!("{}…", "A".repeat(246)),
        ),
        Case::new(
            "filter-first",
            "error",
            format!("{}\tZ", "a".repeat(249)),
            format!("{}Z", "a".repeat(249)),
        ),
        Case::new("short-ask", "ask", "Continue?".into(), "Continue?".into()),
        Case::new(
            "completion",
            "turn_result",
            "R".repeat(4096),
            result_preview,
        ),
        Case::without_notification("focused-ask", "ask", question.clone(), true),
        Case::without_notification("focused-error", "error", error.clone(), true),
        Case::without_notification("notice", "notice", error, false),
        Case::new(
            "ask-tail",
            "ask",
            format!("{question}\n\n{QUESTION_TAIL}"),
            cjk_preview,
        ),
    ];
    let mut failures = Vec::new();
    let mut over_budget = Vec::new();
    for case in cases {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let bodies = runtime.block_on(capture(&case));
        let body_sizes: Vec<_> = bodies.iter().map(String::len).collect();
        let frame_sizes: Vec<_> = body_sizes.iter().map(|size| size + 5).collect();
        eprintln!(
            "{}: bodies {body_sizes:?}, frames {frame_sizes:?}",
            case.name
        );
        if body_sizes.iter().any(|&size| size > 250) || frame_sizes.iter().any(|&size| size > 255) {
            over_budget.push(case.name);
        }
        if bodies != case.notification.as_slice() {
            failures.push(case.name);
        }
    }
    assert!(
        over_budget.is_empty(),
        "oversized OSC 9 frame(s) in {over_budget:?}"
    );
    assert!(
        failures.is_empty(),
        "unexpected OSC 9 frame(s) in {failures:?}"
    );
}
