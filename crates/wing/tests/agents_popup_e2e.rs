//! Exercise `/agents` over a PTY and observe the real HTTP requests.

#![cfg(unix)]

#[allow(dead_code)]
#[path = "common/e2e.rs"]
mod e2e;
#[allow(dead_code)]
#[path = "common/pty.rs"]
mod pty;

use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::net::TcpStream;
use tokio::sync::{Notify, Semaphore, broadcast, watch};
use tokio_tungstenite::tungstenite::Message;

const RESOLVED: &str = include_str!("../../wing-api-client/tests/fixtures/resolved_agent_v2.json");
const DIRECTORY: &str =
    r#"{"agents":["writer","review","draft-default"],"default_agent":"draft-default"}"#;
const FRAME: Duration = Duration::from_secs(5);

#[derive(Clone)]
struct Gateway {
    requests: Arc<Mutex<Vec<(String, Value)>>>,
    entered: Arc<Semaphore>,
    request_changed: Arc<Notify>,
    ws_messages: Arc<Mutex<Vec<Value>>>,
    ws_closed: Arc<Semaphore>,
    release: watch::Receiver<bool>,
    events: broadcast::Sender<Value>,
}

async fn handle_connection(mut stream: TcpStream, mut gateway: Gateway) {
    let mut buffer = Vec::new();
    while let Some((head, body)) = e2e::read_request(&mut stream, &mut buffer).await {
        let path = e2e::request_path(&head);
        let request = if body.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&body).unwrap()
        };
        gateway
            .requests
            .lock()
            .unwrap()
            .push((path.into(), request.clone()));
        gateway.request_changed.notify_one();
        let response = match path {
            "/ws" => {
                let mut ws = e2e::upgrade_websocket(stream, &head).await.unwrap();
                let mut events = gateway.events.subscribe();
                e2e::send_connected(&mut ws, "agents-fixture").await.unwrap();
                loop {
                    tokio::select! {
                        Ok(event) = events.recv() => {
                            if ws.send(Message::Text(event.to_string().into())).await.is_err() {
                                break;
                            }
                        }
                        frame = ws.next() => match frame {
                            Some(Ok(Message::Text(text))) => {
                                let request: Value = serde_json::from_str(&text).unwrap();
                                if request["content"] == "wire-probe" {
                                    let mut reply = event_fixture("text", &request);
                                    reply["content"] = json!("wire-ready");
                                    let _ = gateway.events.send(reply);
                                    let _ = gateway.events.send(event_fixture("turn_result", &request));
                                }
                                gateway.ws_messages.lock().unwrap().push(request);
                            }
                            Some(Ok(frame)) if !frame.is_close() => {}
                            _ => break,
                        },
                    }
                }
                gateway.ws_closed.add_permits(1);
                return;
            }
            "/api/health" => r#"{"service":"wing-gateway","status":"ok","version":"test","uptime":1}"#.into(),
            "/api/settings/status" => r#"{"valid":true,"setup_mode":false,"problems":[]}"#.into(),
            "/api/commands" => r#"{"commands":[]}"#.into(),
            "/api/agent/resolve" => RESOLVED.into(),
            "/api/agents" => {
                assert!(head.starts_with("GET "));
                gateway.entered.add_permits(1);
                if gateway.release.wait_for(|released| *released).await.is_err() {
                    return;
                }
                DIRECTORY.into()
            }
            "/api/session/create" => json!({
                "session_id": request["session_id"], "template_name": "draft-default", "backend": "file"
            }).to_string(),
            "/api/session/send" => {
                let mut snapshot = event_fixture("sync_session", &request);
                snapshot["messages"] = json!([{"role":"user","content":"seed-ready","uuid":"seed"}]);
                snapshot["status"] = json!("idle");
                snapshot["draft"] = Value::Null;
                snapshot["uncommitted"] = Value::Null;
                snapshot["turn_started_at"] = Value::Null;
                for key in ["uncommitted_tools", "events", "pending_user_messages"] {
                    snapshot[key] = json!([]);
                }
                snapshot["tool_execution_timings"] = json!({});
                let _ = gateway.events.send(snapshot);
                let _ = gateway.events.send(event_fixture("turn_result", &request));
                json!({"ok": true, "request_id": request["request_id"]}).to_string()
            }
            "/api/session/subscribe" | "/api/session/unsubscribe" | "/api/session/update" => {
                r#"{"ok":true}"#.into()
            }
            _ => {
                if e2e::send_json_with_status(&mut stream, "404 Not Found", "{}").await.is_err() {
                    return;
                }
                continue;
            }
        };
        if e2e::send_json(&mut stream, &response).await.is_err() {
            return;
        }
    }
}

fn event_fixture(kind: &str, request: &Value) -> Value {
    let mut event = include_str!("fixtures/wire_events.jsonl")
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .find(|event| event["type"] == kind)
        .unwrap();
    event["session_id"] = request["session_id"].clone();
    event["request_id"] = request["request_id"].clone();
    event
}

struct Scratch(PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn has_marker(bytes: &[u8], marker: &[u8]) -> bool {
    bytes.windows(marker.len()).any(|window| window == marker)
}

fn wait_frame(master: &OwnedFd, marker: &str) {
    let found = |bytes: &[u8]| has_marker(bytes, marker.as_bytes());
    let bytes = pty::read_written(master.as_raw_fd(), FRAME, found);
    assert!(
        found(&bytes),
        "missing frame marker {marker:?}: {:?}",
        String::from_utf8_lossy(&bytes[..bytes.len().min(1300)])
    );
}

fn key(master: &OwnedFd, bytes: &[u8]) {
    pty::write_all(master.as_raw_fd(), bytes);
}

async fn matrix_case(
    existing: bool,
    filter: &str,
    early: &[u8],
    height: u16,
) -> (usize, Vec<Value>) {
    let (release, gate) = watch::channel(false);
    let gateway = Gateway {
        requests: Arc::default(),
        entered: Arc::new(Semaphore::new(0)),
        request_changed: Arc::default(),
        ws_messages: Arc::default(),
        ws_closed: Arc::new(Semaphore::new(0)),
        release: gate,
        events: broadcast::channel(8).0,
    };
    let tag = format!("{existing}-{filter}-{early:?}-{height}");
    let (home, _) = e2e::start_fake_gateway(
        "wing-agents-popup",
        &tag,
        gateway.clone(),
        handle_connection,
    )
    .await;
    let scratch = Scratch(home);
    let home = &scratch.0;
    std::fs::create_dir(home.join("tui")).unwrap();
    std::fs::write(home.join("tui/config.yaml"), "rendering:\n  images: off\n").unwrap();
    std::fs::create_dir(home.join("workspace")).unwrap();

    let (master, slave) = pty::openpty_pair();
    let (master, slave) = unsafe { (OwnedFd::from_raw_fd(master), OwnedFd::from_raw_fd(slave)) };
    let size = libc::winsize {
        ws_row: height,
        ws_col: 100,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    unsafe {
        assert_eq!(
            libc::fcntl(master.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC),
            0
        );
        assert_eq!(libc::ioctl(slave.as_raw_fd(), libc::TIOCSWINSZ, &size), 0);
    }
    let mut command = e2e::wing_command(&["tui"], home);
    command
        .env_clear()
        .env("HOME", home)
        .env("WING_HOME", home)
        .env("TERM", "xterm-256color")
        .current_dir(home.join("workspace"))
        .stdin(slave.try_clone().unwrap())
        .stdout(slave);
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut child = command.spawn().unwrap();
    wait_frame(&master, "\x1b[?25h");
    if existing {
        key(&master, b"seed\r");
        wait_frame(&master, "seed-ready");
        key(&master, b"wire-probe\r");
        wait_frame(&master, "wire-ready");
    }
    let ws_before = gateway.ws_messages.lock().unwrap().clone();
    assert_eq!(
        ws_before.len(),
        usize::from(existing),
        "{tag}: control traffic"
    );
    if let Some(message) = ws_before.first() {
        assert_eq!(message["content"], "wire-probe");
    }
    let start = gateway.requests.lock().unwrap().len();
    let paste = format!("\x1b[200~/agents {filter}\x1b[201~");
    key(&master, paste.as_bytes());
    tokio::time::timeout(FRAME, gateway.entered.acquire())
        .await
        .unwrap()
        .unwrap()
        .forget();
    wait_frame(&master, "Loading agent templates");
    if !early.is_empty() {
        key(&master, early);
        key(&master, b"\x03");
        wait_frame(&master, "Press Ctrl+C again");
    }
    let mutations = |requests: &[(String, Value)]| {
        requests[start..]
            .iter()
            .filter(|(path, _)| {
                matches!(
                    path.as_str(),
                    "/api/agent/resolve"
                        | "/api/session/update"
                        | "/api/session/send"
                        | "/api/session/create"
                )
            })
            .cloned()
            .collect::<Vec<_>>()
    };
    assert!(
        mutations(&gateway.requests.lock().unwrap()).is_empty(),
        "{tag}: mutation while loading"
    );
    release.send(true).unwrap();
    let result = if filter == "review" {
        "review"
    } else {
        // The unchanged o in No is omitted from the terminal diff.
        " matching agent templates"
    };
    wait_frame(&master, result);
    // A sidebar frame confirms the candidate write has returned to the event loop.
    key(&master, b"\x1bOQ");
    wait_frame(&master, "· F2");
    assert!(
        mutations(&gateway.requests.lock().unwrap()).is_empty(),
        "{tag}: mutation before confirmation"
    );
    key(&master, b"\r");
    if filter != "absent" {
        tokio::time::timeout(FRAME, async {
            while mutations(&gateway.requests.lock().unwrap()).is_empty() {
                gateway.request_changed.notified().await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("{tag}: missing confirmed request"));
    }
    key(&master, b"\x03\x03");
    wait_frame(&master, "\x1b[?1049l");
    assert!(
        tokio::time::timeout(FRAME, child.wait())
            .await
            .unwrap()
            .unwrap()
            .success(),
        "{tag}"
    );

    tokio::time::timeout(FRAME, gateway.ws_closed.acquire())
        .await
        .unwrap()
        .unwrap()
        .forget();
    assert_eq!(
        *gateway.ws_messages.lock().unwrap(),
        ws_before,
        "{tag}: unexpected WebSocket message"
    );
    let requests = gateway.requests.lock().unwrap();
    let dir_count = requests[start..]
        .iter()
        .filter(|(path, _)| path == "/api/agents")
        .count();
    let changes = mutations(&requests);
    let mut templates = Vec::new();
    for (path, body) in changes {
        if existing {
            let (_, seed) = requests[..start]
                .iter()
                .find(|(path, _)| path == "/api/session/create")
                .unwrap();
            assert_eq!(path, "/api/session/update", "{tag}: {body}");
            assert_eq!(body["session_id"], seed["session_id"], "{tag}");
            templates.push(body["agent"].clone());
        } else {
            assert_eq!(path, "/api/agent/resolve", "{tag}: {body}");
            templates.push(body["template"].clone());
        }
    }
    (dir_count, templates)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn template_confirmation_waits_for_a_visible_candidate() {
    for existing in [false, true] {
        for filter in ["review", "absent"] {
            for early in [b"".as_slice(), b"\r", b"\t"] {
                let (gets, templates) = matrix_case(existing, filter, early, 30).await;
                assert_eq!(
                    gets, 1,
                    "existing={existing}, filter={filter}, early={early:?}"
                );
                assert_eq!(
                    templates,
                    if filter == "review" {
                        vec![json!("review")]
                    } else {
                        vec![]
                    }
                );
            }
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn short_draft_terminal_still_shows_the_template_panel() {
    let (gets, templates) = matrix_case(false, "review", b"\r", 19).await;
    assert_eq!(gets, 1);
    assert_eq!(templates, [json!("review")]);
}
