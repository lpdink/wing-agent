//! Drive the real `/model` card in a PTY and verify the request behind the selection.

#![cfg(unix)]

use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use regex::Regex;
use serde_json::{Value, json};
use tokio::net::TcpStream;
use tokio::sync::Notify;
use tokio_tungstenite::{WebSocketStream, tungstenite::Message};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

#[allow(dead_code)]
#[path = "common/e2e.rs"]
mod e2e;
#[allow(dead_code)]
#[path = "common/pty.rs"]
mod pty;

use e2e::{
    read_request, request_path, send_json, send_json_with_status, start_fake_gateway,
    upgrade_websocket, wing_command,
};
use pty::{openpty_pair, read_written, write_all};

const SESSION: &str = "20260101-000000-a11ce001";
const HEIGHT: usize = 35;
const RESIZE_MODEL: &str = "Resize choice";
const RESIZE_ID: &str = "resize-id";
const FRAME_TIMEOUT: Duration = Duration::from_secs(5);

fn provider(short: bool, page: usize) -> String {
    if short {
        format!("p{page}")
    } else {
        format!("endpoint-region-0{page}")
    }
}

fn model_id(page: usize) -> String {
    format!("id{page}")
}

#[derive(Clone)]
struct Gateway {
    case: Case,
    requests: Arc<Mutex<Vec<(String, Value)>>>,
    subscribed: Arc<Notify>,
    applied: Arc<Notify>,
    ws_closed: Arc<Notify>,
    unexpected: Arc<Mutex<Vec<String>>>,
}

async fn handle_connection(mut stream: TcpStream, gateway: Gateway) {
    let mut buffer = Vec::new();
    while let Some((head, bytes)) = read_request(&mut stream, &mut buffer).await {
        let path = request_path(&head);
        let body = if bytes.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&bytes).unwrap()
        };
        gateway
            .requests
            .lock()
            .unwrap()
            .push((path.into(), body.clone()));
        let initial_provider = provider(gateway.case.short, 0);
        let response = match path {
            "/ws" => {
                let mut ws = upgrade_websocket(stream, &head).await.unwrap();
                ws.send(Message::Text(
                    json!({
                        "type": "connected", "client_id": "model-picker",
                        "session_list_watch": 1, "session_list_token": "fixture-token"
                    })
                    .to_string()
                    .into(),
                ))
                .await
                .unwrap();
                tokio::select! {
                    () = gateway.subscribed.notified() => {},
                    () = record_ws_requests(&mut ws, &gateway) => {
                        gateway.ws_closed.notify_one();
                        return;
                    },
                }
                let snapshot = json!({
                    "type": "sync_session", "session_id": SESSION, "status": "idle",
                    "created_at": "2026-01-01T00:00:00", "request_id": "picker-fixture",
                    "pending_user_messages": [],
                    "messages": [{"role": "assistant", "content": "Bound fixture ready", "uuid": "fixture-marker"}],
                    "agent": {"model_name": "Ultra", "model_id": "id0", "provider_name": initial_provider}
                });
                ws.send(Message::Text(snapshot.to_string().into()))
                    .await
                    .unwrap();
                record_ws_requests(&mut ws, &gateway).await;
                gateway.ws_closed.notify_one();
                return;
            }
            "/api/health" => {
                json!({"service": "wing-gateway", "status": "ok", "version": "test", "uptime": 1})
            }
            "/api/settings/status" => json!({"valid": true, "setup_mode": false, "problems": []}),
            "/api/commands" => json!({"commands": []}),
            "/api/agent/resolve" => {
                let mut resolved: Value = serde_json::from_str(include_str!(
                    "../../wing-api-client/tests/fixtures/resolved_agent_v2.json"
                ))
                .unwrap();
                let page = body["agent"]["model_id"]
                    .as_str()
                    .map(|id| id.strip_prefix("id").unwrap().parse().unwrap())
                    .unwrap_or(0);
                resolved["model_id"] = json!(model_id(page));
                resolved["model"] = json!("Ultra");
                resolved["model_display_name"] = json!("Ultra");
                resolved["provider_name"] = json!(provider(gateway.case.short, page));
                resolved
            }
            "/api/models" => json!({"providers": (0..5).map(|page| json!({
                "provider": provider(gateway.case.short, page),
                "models": if gateway.case.resize && page == 3 {
                    json!([{"id": model_id(page), "name": "Ultra"}, {"id": RESIZE_ID, "name": RESIZE_MODEL}])
                } else {
                    json!([{"id": model_id(page), "name": "Ultra", "display_name": "Ultra"}])
                }
            })).collect::<Vec<_>>()}),
            "/api/session/list/subscribe" => json!({
                "generation": body["generation"], "seq": 0,
                "sessions": [{"id": SESSION, "name": "Picker session", "status": "idle", "sort_time": 0.0}]
            }),
            "/api/session/resume" => json!({"session_id": SESSION}),
            "/api/session/subscribe" => {
                gateway.subscribed.notify_one();
                json!({"ok": true})
            }
            "/api/session/update" | "/api/session/unsubscribe" => json!({"ok": true}),
            "/api/session/info" => json!({
                "model": "Ultra", "model_id": "id0", "provider_name": initial_provider,
                "api_url": "http://provider.invalid/v1", "tools": [], "total_tokens": 0,
                "context_window_tokens": 128000, "thinking": false, "yolo": false,
                "context_stats": {"message_count": 1, "total_tokens": 0}, "status": "idle"
            }),
            _ => {
                gateway.unexpected.lock().unwrap().push(path.into());
                if send_json_with_status(
                    &mut stream,
                    "404 Not Found",
                    r#"{"error":"unexpected_fixture_request"}"#,
                )
                .await
                .is_err()
                {
                    return;
                }
                continue;
            }
        };
        if send_json(&mut stream, &response.to_string()).await.is_err() {
            return;
        }
        if path == "/api/session/update"
            || (path == "/api/agent/resolve" && !body["agent"]["model_id"].is_null())
        {
            gateway.applied.notify_one();
        }
    }
}

async fn record_ws_requests(ws: &mut WebSocketStream<TcpStream>, gateway: &Gateway) {
    while let Some(Ok(message)) = ws.next().await {
        if let Message::Text(text) = message {
            let mut requests = gateway.requests.lock().unwrap();
            requests.push(("/ws/message".into(), json!(text.as_str())));
        }
    }
}

// Replay the cursor-addressed screen updates emitted by the crossterm backend.
// Comparing the raw output would count stale names left in earlier frames.
fn screen(bytes: &[u8], width: usize) -> Vec<String> {
    static TOKENS: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?s)\x1b\[(?:[0-?]*[ -/]*[@-~])|\x1b\][^\x07\x1b]*(?:\x07|\x1b\\)|\x1b.|.")
            .unwrap()
    });
    let mut cells = vec![vec![' '; width]; HEIGHT];
    let (mut row, mut col) = (0, 0);
    for token in TOKENS.find_iter(&String::from_utf8_lossy(bytes)) {
        let token = token.as_str();
        if let Some(csi) = token.strip_prefix("\x1b[") {
            if csi.is_empty() {
                continue;
            }
            let (params, command) = csi.split_at(csi.len() - 1);
            let mut positions = params
                .split(';')
                .map(|n| n.parse::<usize>().unwrap_or(1).max(1) - 1);
            match command {
                "H" | "f" => {
                    row = positions.next().unwrap_or(0);
                    col = positions.next().unwrap_or(0);
                }
                "G" => col = positions.next().unwrap_or(0),
                "J" if params == "2" => cells.iter_mut().for_each(|line| line.fill(' ')),
                "K" if params.is_empty() || params == "0" => {
                    if let Some(line) = cells.get_mut(row).and_then(|line| line.get_mut(col..)) {
                        line.fill(' ');
                    }
                }
                "m" => {}                       // Style changes do not move or erase cells.
                "p" if params == "?5522$" => {} // Clipboard capability query.
                "h" | "l"
                    if matches!(
                        params,
                        "?25"
                            | "?1000"
                            | "?1002"
                            | "?1003"
                            | "?1004"
                            | "?1006"
                            | "?1049"
                            | "?2004"
                            | "?5522"
                    ) => {}

                "u" if params.starts_with(['>', '<']) => {} // Keyboard protocol stack.
                _ => panic!("unhandled CSI in model picker fixture: {token:?}"),
            }
        } else if !token.starts_with('\x1b') {
            let ch = token.chars().next().unwrap();
            match ch {
                '\r' => col = 0,
                '\n' => row += 1,
                ch => {
                    let columns = ch.width().unwrap_or(0);
                    if columns > 0 && row < HEIGHT && col + columns <= width {
                        cells[row][col] = ch;
                        cells[row][col + 1..col + columns].fill(' ');
                        col += columns;
                    }
                }
            }
        }
    }
    cells
        .into_iter()
        .map(|row| row.into_iter().collect())
        .collect()
}

#[test]
#[should_panic(expected = "unhandled CSI in model picker fixture")]
fn replay_rejects_unsupported_cursor_motion() {
    screen(b"\x1b[1A", 54);
}

#[derive(Debug, PartialEq, Eq)]
struct Card {
    title: String,
    tabs: String,
    underline: String,
    selection: Option<String>,
}

impl Card {
    fn read(frame: &[String]) -> Option<Self> {
        let start = frame.iter().position(|row| row.contains("╭─ Model"))?;
        let title = frame[start].trim();
        let body = frame.get(start + 1..)?;
        let bottom = body
            .iter()
            .position(|row| row.trim_start().starts_with('╰'))?;
        if bottom < 3 || body[bottom].trim().width() != title.width() {
            return None;
        }
        Some(Self {
            title: title.into(),
            tabs: body[1].trim_end().into(),
            underline: body[2].trim_end().into(),
            selection: body[3..bottom]
                .iter()
                .find(|row| row.contains('❯'))
                .map(|row| row.trim().into()),
        })
    }

    fn underlines(&self, label: &str) -> bool {
        let Some(start) = self.tabs.find(label) else {
            return false;
        };
        let Some(underline) = self.underline.find('▔') else {
            return false;
        };
        self.tabs[..start].width() == self.underline[..underline].width()
            && self.underline.chars().filter(|ch| *ch == '▔').count() == label.width()
            && self.underline[underline..].starts_with(&"▔".repeat(label.width()))
    }
}

struct Terminal {
    master: OwnedFd,
    width: usize,
    wire: Vec<u8>,
}

impl Terminal {
    fn send(&self, keys: &[u8]) {
        write_all(self.master.as_raw_fd(), keys);
    }

    fn wait(&mut self, budget: Duration, ready: impl Fn(&[String]) -> bool) -> Vec<String> {
        let previous = screen(&self.wire, self.width);
        if ready(&previous) {
            return previous;
        }
        let output = read_written(self.master.as_raw_fd(), budget, |output| {
            let wire = [self.wire.as_slice(), output].concat();
            ready(&screen(&wire, self.width))
        });
        self.wire.extend(output);
        screen(&self.wire, self.width)
    }

    fn resize(&mut self, width: usize) {
        set_size(self.master.as_raw_fd(), width);
        self.width = width;
        self.wire.clear();
    }
}

fn set_size(fd: std::os::fd::RawFd, width: usize) {
    let size = libc::winsize {
        ws_row: HEIGHT as u16,
        ws_col: width as u16,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    assert_eq!(unsafe { libc::ioctl(fd, libc::TIOCSWINSZ, &size) }, 0);
}

#[derive(Debug, Clone, Copy)]
struct Case {
    width: usize,
    short: bool,
    bound: bool,
    pages: &'static [usize],
    apply: bool,
    resize: bool,
}

struct Scratch(PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn configure(home: &Path) {
    std::fs::create_dir_all(home.join("tui")).unwrap();
    std::fs::write(home.join("tui/config.yaml"), "rendering:\n  images: off\n").unwrap();
}

async fn run_case(case: Case, tag: usize) -> Vec<(usize, usize, Card)> {
    let gateway = Gateway {
        case,
        requests: Arc::default(),
        subscribed: Arc::default(),
        applied: Arc::default(),
        ws_closed: Arc::default(),
        unexpected: Arc::default(),
    };
    let (home, _) = start_fake_gateway(
        "wing-model-picker",
        &tag.to_string(),
        gateway.clone(),
        handle_connection,
    )
    .await;
    let home = Scratch(home);
    configure(&home.0);
    let (master, slave) = openpty_pair();
    let (master, slave) = unsafe { (OwnedFd::from_raw_fd(master), OwnedFd::from_raw_fd(slave)) };
    assert_eq!(
        unsafe { libc::fcntl(master.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) },
        0
    );
    set_size(slave.as_raw_fd(), case.width);
    let mut command = wing_command(&["tui"], &home.0);
    command
        .env_clear()
        .env("WING_HOME", &home.0)
        .env("HOME", &home.0)
        .env("TERM", "xterm-256color")
        .current_dir(&home.0)
        .stdin(slave.try_clone().unwrap())
        .stdout(slave.try_clone().unwrap());
    // Make the PTY the controlling terminal so resize sends SIGWINCH to wing.
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() < 0 || libc::ioctl(0, libc::TIOCSCTTY, 0) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let child = command.spawn().unwrap();
    drop(command);
    drop(slave);
    let mut terminal = Terminal {
        master,
        width: case.width,
        wire: Vec::new(),
    };
    let before_apply = gateway.requests.clone();
    let (terminal, cards) = tokio::task::spawn_blocking(move || {
        let ready = |rows: &[String]| rows.iter().any(|row| row.contains("Ultra"));
        assert!(
            ready(&terminal.wait(FRAME_TIMEOUT, ready)),
            "startup: {case:?}"
        );
        if case.bound {
            terminal.send(b"/ss");
            let candidate = |rows: &[String]| rows.iter().any(|row| row.contains("Picker session"));
            let frame = terminal.wait(FRAME_TIMEOUT, candidate);
            assert!(
                candidate(&frame),
                "session candidate: {case:?}\n{}",
                frame.join("\n")
            );
            terminal.send(b"\r");
            let ready =
                |rows: &[String]| rows.iter().any(|row| row.contains("Bound fixture ready"));
            let frame = terminal.wait(FRAME_TIMEOUT, ready);
            assert!(
                ready(&frame),
                "resume: {case:?}\n{}\n{:?}",
                frame.join("\n"),
                before_apply.lock().unwrap()
            );
        }
        let mut cards = Vec::new();
        let mut previous = 0;
        for &page in case.pages {
            let keys = if cards.is_empty() {
                b"/model\r".as_slice()
            } else if page > previous {
                b"\x1b[C"
            } else {
                b"\x1b[D"
            };
            terminal.send(keys);
            cards.push((case.width, page, read_card(&mut terminal, case, page, None)));
            previous = page;
        }
        if case.resize {
            terminal.send(b"\x1b[B");
            for width in [case.width, 54, case.width] {
                if width != terminal.width {
                    terminal.resize(width);
                }
                let card = read_card(&mut terminal, case, previous, Some(RESIZE_MODEL));
                cards.push((width, previous, card));
            }
        }
        assert_eq!(
            before_apply
                .lock()
                .unwrap()
                .iter()
                .filter(|(path, body)| {
                    path == "/api/session/update"
                        || (path == "/api/agent/resolve" && !body["agent"]["model_id"].is_null())
                })
                .count(),
            0,
            "navigation must not apply a model: {case:?}"
        );
        terminal.send(if case.apply { b"\r" } else { b"\x1b" });
        let closed = |rows: &[String]| !rows.iter().any(|row| row.contains("╭─ Model"));
        assert!(
            closed(&terminal.wait(FRAME_TIMEOUT, closed)),
            "picker did not close: {case:?}"
        );
        if !case.apply {
            terminal.send(b"cancel-check");
            let editing = |rows: &[String]| rows.iter().any(|row| row.contains("cancel-check"));
            assert!(
                editing(&terminal.wait(FRAME_TIMEOUT, editing)),
                "cancel: {case:?}"
            );
        }
        (terminal, cards)
    })
    .await
    .unwrap();
    if case.apply {
        tokio::time::timeout(FRAME_TIMEOUT, gateway.applied.notified())
            .await
            .expect("confirmation did not reach the fake gateway");
    }
    terminal.send(b"\x03\x03");
    let output = tokio::time::timeout(FRAME_TIMEOUT, child.wait_with_output())
        .await
        .unwrap()
        .unwrap();
    drop(terminal);
    tokio::time::timeout(FRAME_TIMEOUT, gateway.ws_closed.notified())
        .await
        .expect("TUI websocket did not close");
    assert!(
        output.status.success(),
        "{case:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let unexpected = gateway.unexpected.lock().unwrap();
    assert!(
        unexpected.is_empty(),
        "{case:?}: unexpected requests {unexpected:?}"
    );
    let requests = gateway.requests.lock().unwrap();
    let bodies = |path: &str| -> Vec<&Value> {
        requests
            .iter()
            .filter(|(actual, _)| actual == path)
            .map(|(_, body)| body)
            .collect()
    };
    assert_eq!(bodies("/api/models").len(), 1, "{case:?}: {requests:?}");
    for path in ["/api/session/create", "/api/session/send", "/ws/message"] {
        assert!(bodies(path).is_empty(), "{case:?}: {requests:?}");
    }
    let updates = bodies("/api/session/update");
    let resolves = bodies("/api/agent/resolve");
    assert_eq!(
        updates.len(),
        usize::from(case.bound && case.apply),
        "{case:?}: {requests:?}"
    );
    assert_eq!(
        resolves.len(),
        1 + usize::from(!case.bound && case.apply),
        "{case:?}: {requests:?}"
    );
    assert!(
        resolves[0]["agent"]["model_id"].is_null(),
        "{case:?}: {requests:?}"
    );
    let expected = if case.resize {
        RESIZE_ID.into()
    } else {
        model_id(*case.pages.last().unwrap())
    };
    if let Some(update) = updates.first() {
        assert_eq!(update["session_id"], SESSION, "{case:?}: {requests:?}");
        assert_eq!(update["model_id"], expected, "{case:?}: {requests:?}");
    }
    if let Some(resolve) = resolves.get(1) {
        assert_eq!(
            resolve["agent"]["model_id"], expected,
            "{case:?}: {requests:?}"
        );
    }
    cards
}

fn read_card(terminal: &mut Terminal, case: Case, page: usize, selected: Option<&str>) -> Card {
    let label = provider(case.short, page);
    let width = terminal.width;
    let expected_width = (width - 4).min(88);
    let matches = |card: &Card| {
        (case.short || card.title.width() == expected_width)
            && card.underlines(&label)
            && selected.is_none_or(|model| {
                card.selection
                    .as_ref()
                    .is_some_and(|row| row.contains(&format!("❯ {model}")))
            })
    };
    let frame = terminal.wait(FRAME_TIMEOUT, |rows| {
        Card::read(rows).is_some_and(|card| matches(&card))
    });
    let card = Card::read(&frame)
        .unwrap_or_else(|| panic!("missing model card: {case:?}\n{}", frame.join("\n")));
    if selected.is_some() {
        assert!(
            matches(&card),
            "resize selection at width {width}, page {page}: {card:?}"
        );
    }
    card
}

const ALL_PAGES: &[usize] = &[0, 1, 2, 3, 4];

async fn check_cases(cases: impl IntoIterator<Item = Case>, start_tag: usize) {
    let mut failures = Vec::new();
    for (index, case) in cases.into_iter().enumerate() {
        let cards = run_case(case, start_tag + index).await;
        for (width, page, card) in &cards {
            let label = provider(case.short, *page);
            let initial = provider(case.short, 0);
            let card_width = card.title.width();
            let expected_width = (width - 4).min(88);
            if !card.underlines(&label)
                || !card.title.contains(&format!("● Ultra · {initial}"))
                || (!case.short && card_width != expected_width)
            {
                failures.push(format!(
                    "{case:?}: width {width}, page {page}, card {card_width}: {card:?}"
                ));
            }
        }
        if !case.short && case.width == 54 && case.pages == ALL_PAGES {
            let last = &cards[2..5];
            if last[0].2 == last[1].2 || last[0].2 == last[2].2 || last[1].2 == last[2].2 {
                failures.push(format!(
                    "{case:?}: last three pages are not distinguishable: {last:?}"
                ));
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[tokio::test]
async fn draft_picker_keeps_the_selected_provider_visible_before_apply_or_cancel() {
    let cases = [54, 80, 120].into_iter().flat_map(|width| {
        [
            (&ALL_PAGES[..3], false, true),
            (&ALL_PAGES[..4], false, true),
            (ALL_PAGES, false, true),
            (ALL_PAGES, true, true),
            (ALL_PAGES, false, false),
        ]
        .map(move |(pages, short, apply)| Case {
            width,
            short,
            bound: false,
            pages,
            apply,
            resize: false,
        })
    });
    check_cases(cases, 0).await;
}

#[tokio::test]
async fn bound_picker_applies_to_the_same_session_and_keeps_its_page_on_resize() {
    let cases = [54, 120].into_iter().flat_map(|width| {
        [
            (ALL_PAGES, true),
            (&[0, 1, 2, 3, 4, 3][..], true),
            (ALL_PAGES, false),
        ]
        .map(move |(pages, apply)| Case {
            width,
            short: false,
            bound: true,
            pages,
            apply,
            resize: false,
        })
    });
    let resize = Case {
        width: 120,
        short: false,
        bound: true,
        pages: &[0, 1, 2, 3],
        apply: true,
        resize: true,
    };
    check_cases(cases.chain([resize]), 100).await;
}
