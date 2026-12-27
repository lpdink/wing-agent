//! Cache-first settings refreshes exercised through ordinary keys and a loopback gateway.
#![cfg(unix)]

#[allow(dead_code)]
#[path = "common/e2e.rs"]
mod e2e;
#[allow(dead_code)]
#[path = "common/pty.rs"]
mod pty;

use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::path::PathBuf;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;

use futures_util::StreamExt;
use serde_json::{Value, json};
use tokio::net::TcpStream;
use tokio::sync::Semaphore;
use tokio_tungstenite::tungstenite::Message;

use e2e::{
    read_request, request_path, send_connected, send_json, send_json_with_status,
    start_fake_gateway, upgrade_websocket, wing_command,
};
use pty::{openpty_pair, read_written, write_all};

const WAIT: Duration = Duration::from_secs(5);
const SCHEMA_PATH: &str = "/api/settings/schema";
const GET_PATH: &str = "/api/settings/get";
const SET_PATH: &str = "/api/settings/set";
const STALE: &str = "已被其它客户端修改";

#[derive(Clone, Copy)]
enum Reply {
    Same,
    Changed,
    Conflict,
    ReadError,
}

struct Gateway {
    reply: Reply,
    requests: Mutex<Vec<String>>,
    saves: Mutex<Vec<Value>>,
    ws_messages: Mutex<Vec<Message>>,
    ws_disconnected: Semaphore,
    refresh_requested: Semaphore,
    release_refresh: Semaphore,
    refresh_sent: Semaphore,
}

fn schema(path: &str) -> String {
    json!({
        "version": "fixture", "config_path": path,
        "groups": [{"id": "providers", "title": "Providers", "members": ["providers"]}],
        "root": {"key": "config", "path": "config", "title": "Config", "doc": "", "kind": "object",
            "children": [{"key": "providers", "path": "providers", "title": "Providers", "doc": "", "kind": "list",
                "element": {"key": "[]", "path": "providers[]", "title": "Provider", "doc": "", "kind": "object",
                    "children": [{"key": "name", "path": "providers[].name", "title": "name", "doc": "", "kind": "str", "required": true}]}}]},
    })
    .to_string()
}

fn document(name: &str) -> Value {
    json!({"providers": [{"name": name}]})
}

async fn serve(mut stream: TcpStream, gateway: Arc<Gateway>) {
    let mut buffer = Vec::new();
    while let Some((head, body)) = read_request(&mut stream, &mut buffer).await {
        let path = request_path(&head);
        let count = {
            let mut requests = gateway.requests.lock().unwrap();
            requests.push(path.to_owned());
            requests.iter().filter(|request| *request == path).count()
        };
        let (status, payload) = match path {
            "/ws" => {
                let mut ws = upgrade_websocket(stream, &head).await.unwrap();
                send_connected(&mut ws, "settings-refresh-fixture")
                    .await
                    .unwrap();
                while let Some(Ok(message)) = ws.next().await {
                    if message.is_text() || message.is_binary() {
                        gateway.ws_messages.lock().unwrap().push(message);
                    }
                }
                gateway.ws_disconnected.add_permits(1);
                return;
            }
            "/api/health" => (
                "200 OK",
                r#"{"service":"wing-gateway","status":"ok","version":"fixture","uptime":1}"#.into(),
            ),
            "/api/settings/status" => (
                "200 OK",
                r#"{"valid":true,"setup_mode":false,"fingerprint":"fp1","problems":[]}"#.into(),
            ),
            "/api/commands" => ("200 OK", r#"{"commands":[]}"#.into()),
            "/api/agent/resolve" => (
                "200 OK",
                include_str!("../../wing-api-client/tests/fixtures/resolved_agent_v2.json").into(),
            ),
            SCHEMA_PATH => (
                "200 OK",
                schema(match count {
                    1 => "initial.yaml",
                    2 => "refreshed.yaml",
                    _ => "reloaded.yaml",
                }),
            ),
            GET_PATH => {
                if count == 2 {
                    gateway.refresh_requested.add_permits(1);
                    permit(&gateway.release_refresh).await;
                    if matches!(gateway.reply, Reply::ReadError) {
                        send_json_with_status(
                            &mut stream,
                            "500 Internal Server Error",
                            r#"{"error":"fixture","detail":"settings read failed"}"#,
                        )
                        .await
                        .unwrap();
                        gateway.refresh_sent.add_permits(1);
                        continue;
                    }
                }
                let (name, fingerprint) =
                    if count > 1 && matches!(gateway.reply, Reply::Changed | Reply::Conflict) {
                        ("remote", "fp2")
                    } else {
                        ("original", "fp1")
                    };
                ("200 OK", json!({"values": document(name), "fingerprint": fingerprint, "config_path": "fixture", "setup_mode": false}).to_string())
            }
            SET_PATH => {
                assert!(head.starts_with("POST "));
                gateway
                    .saves
                    .lock()
                    .unwrap()
                    .push(serde_json::from_slice(&body).unwrap());
                if matches!(gateway.reply, Reply::Conflict) {
                    (
                        "409 Conflict",
                        r#"{"error":"conflict","detail":"fixture fingerprint conflict"}"#.into(),
                    )
                } else {
                    (
                        "200 OK",
                        r#"{"ok":false,"fingerprint":"fp1","warnings":[]}"#.into(),
                    )
                }
            }
            _ => (
                "404 Not Found",
                r#"{"detail":"unexpected fixture request"}"#.into(),
            ),
        };
        let result = if status == "200 OK" {
            send_json(&mut stream, &payload).await
        } else {
            send_json_with_status(&mut stream, status, &payload).await
        };
        if result.is_err() {
            return;
        }
        if path == GET_PATH && count == 2 {
            gateway.refresh_sent.add_permits(1);
        }
    }
}

async fn permit(semaphore: &Semaphore) {
    tokio::time::timeout(WAIT, semaphore.acquire())
        .await
        .expect("timed out at fake gateway request barrier")
        .unwrap()
        .forget();
}

struct Home(PathBuf);

impl Home {
    fn lines(&self) -> u64 {
        let config = std::fs::read_to_string(self.0.join("tui/config.yaml")).unwrap();
        let config: Value = serde_yaml_ng::from_str(&config).unwrap();
        config["layout"]["max_input_lines"].as_u64().unwrap()
    }
}

impl Drop for Home {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct Terminal {
    master: OwnedFd,
    scenario: String,
}

impl Terminal {
    fn keys(&self, keys: &[u8]) {
        write_all(self.master.as_raw_fd(), keys);
    }

    fn until(&self, marker: &str) -> String {
        let matches = |bytes: &[u8]| {
            if marker.starts_with('\x1b') {
                bytes
                    .windows(marker.len())
                    .any(|part| part == marker.as_bytes())
            } else {
                terminal_text(bytes).contains(marker)
            }
        };
        let bytes = read_written(self.master.as_raw_fd(), WAIT, matches);
        let text = terminal_text(&bytes);
        assert!(
            matches(&bytes),
            "{}: missing {marker:?} in {text:.1800?}",
            self.scenario
        );
        text
    }

    fn observe(&self, duration: Duration) -> String {
        terminal_text(&read_written(self.master.as_raw_fd(), duration, |_| false))
    }
}

fn terminal_text(bytes: &[u8]) -> String {
    static CONTROL: LazyLock<regex::bytes::Regex> = LazyLock::new(|| {
        regex::bytes::Regex::new(r"\x1b(?:\[[0-?]*[ -/]*[@-~]|\][^\x07\x1b]*(?:\x07|\x1b\\))")
            .unwrap()
    });
    String::from_utf8_lossy(&CONTROL.replace_all(bytes, &b""[..])).into_owned()
}

async fn open_cached(
    tag: &str,
    cols: u16,
    reply: Reply,
) -> (Home, Terminal, tokio::process::Child, Arc<Gateway>) {
    let gateway = Arc::new(Gateway {
        reply,
        requests: Mutex::default(),
        saves: Mutex::default(),
        ws_messages: Mutex::default(),
        ws_disconnected: Semaphore::new(0),
        refresh_requested: Semaphore::new(0),
        release_refresh: Semaphore::new(0),
        refresh_sent: Semaphore::new(0),
    });
    let (home, _) = start_fake_gateway("wing-settings-refresh", tag, gateway.clone(), serve).await;
    let home = Home(home);
    std::fs::create_dir(home.0.join("tui")).unwrap();
    std::fs::write(
        home.0.join("tui/config.yaml"),
        "rendering:\n  images: off\nlayout:\n  max_input_lines: 10\n",
    )
    .unwrap();
    let (master, slave) = openpty_pair();
    let (master, slave) = unsafe {
        let master = OwnedFd::from_raw_fd(master);
        let slave = OwnedFd::from_raw_fd(slave);
        let size = libc::winsize {
            ws_row: 32,
            ws_col: cols,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        assert_eq!(
            libc::fcntl(master.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC),
            0
        );
        assert_eq!(libc::ioctl(slave.as_raw_fd(), libc::TIOCSWINSZ, &size), 0);
        (master, slave)
    };
    let mut command = wing_command(&["tui"], &home.0);
    command
        .env_clear()
        .env("HOME", &home.0)
        .env("WING_HOME", &home.0)
        .env("TERM", "xterm-256color")
        .env("SSH_TTY", "fixture")
        .env("TOKIO_WORKER_THREADS", "2")
        .current_dir(&home.0)
        .stdin(slave.try_clone().unwrap())
        .stderr(slave.try_clone().unwrap())
        .stdout(slave);
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let child = command.spawn().unwrap();
    let terminal = Terminal {
        master,
        scenario: tag.to_owned(),
    };
    terminal.until("\x1b[?25h");
    terminal.keys(b"/settings\r");
    terminal.until("initial.yaml");
    terminal.keys(b"\x1b");
    terminal.until("\x1b[?25h");
    terminal.keys(b"/settings\r");
    permit(&gateway.refresh_requested).await;
    terminal.until("initial.yaml");
    (home, terminal, child, gateway)
}

async fn quit(terminal: Terminal, child: tokio::process::Child, gateway: &Gateway) {
    terminal.keys(b"\x03\x03");
    terminal.until("\x1b[?1049l");
    let output = tokio::time::timeout(WAIT, child.wait_with_output())
        .await
        .unwrap()
        .unwrap();
    assert!(
        output.status.success(),
        "{}: {}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    permit(&gateway.ws_disconnected).await;
    let messages = gateway.ws_messages.lock().unwrap();
    assert!(
        messages.is_empty(),
        "unexpected WebSocket data: {messages:?}"
    );
}

async fn release(terminal: &Terminal, gateway: &Gateway, applied: bool, stale: bool) {
    gateway.release_refresh.add_permits(1);
    permit(&gateway.refresh_sent).await;
    if applied {
        terminal.until("refreshed.yaml");
    } else if stale {
        terminal.until(STALE);
    } else {
        // A retained matching snapshot has no visible update. Watch for the replacement header.
        let output = terminal.observe(Duration::from_millis(200));
        assert!(
            !output.contains("refreshed.yaml"),
            "background refresh replaced the panel"
        );
    }
}

fn assert_requests(gateway: &Gateway, reads: usize, saves: usize) {
    let requests = gateway.requests.lock().unwrap();
    for (path, expected) in [
        (SCHEMA_PATH, reads),
        (GET_PATH, reads),
        (SET_PATH, saves),
        ("/ws", 1),
    ] {
        assert_eq!(
            requests.iter().filter(|request| *request == path).count(),
            expected,
            "{path}: {requests:?}"
        );
    }
    assert!(
        requests.iter().all(|path| matches!(
            path.as_str(),
            SCHEMA_PATH
                | GET_PATH
                | SET_PATH
                | "/ws"
                | "/api/health"
                | "/api/settings/status"
                | "/api/commands"
                | "/api/agent/resolve"
        )),
        "unexpected request: {requests:?}"
    );
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ReleaseAt {
    BeforeEdit,
    DuringEdit,
    AfterEnter,
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn ordinary_keys_survive_the_cache_refresh() {
    for (scenario, keys, tail, saved, cols, changed) in [
        (
            "name-x-same",
            b"/name\r\r".as_slice(),
            b"X",
            Some("alphaX9"),
            112,
            false,
        ),
        (
            "name-x-different",
            b"/name\r\r",
            b"X",
            Some("alphaX9"),
            112,
            true,
        ),
        ("line-same", b"/max_input_lines\r\r", b"5", None, 112, false),
        (
            "line-different",
            b"/max_input_lines\r\r",
            b"5",
            None,
            112,
            true,
        ),
        (
            "name-r-narrow",
            b"/name\r\r",
            b"R",
            Some("alphaR9"),
            80,
            false,
        ),
        (
            "name-r-wide",
            b"/name\r\r",
            b"R",
            Some("alphaR9"),
            112,
            false,
        ),
    ] {
        for at in [
            ReleaseAt::BeforeEdit,
            ReleaseAt::AfterEnter,
            ReleaseAt::DuringEdit,
        ] {
            let tag = format!("{scenario}-{at:?}");
            let (home, terminal, child, gateway) = open_cached(
                &tag,
                cols,
                if changed { Reply::Changed } else { Reply::Same },
            )
            .await;
            if at == ReleaseAt::BeforeEdit {
                release(&terminal, &gateway, true, false).await;
            }
            terminal.keys(keys);
            terminal.until("Ctrl+U 清空");
            terminal.keys(b"\x15");
            if saved.is_some() {
                terminal.keys(b"alpha9\x1b[D");
                terminal.until("9");
            } else {
                terminal.keys(b"2");
                terminal.until("2");
            }
            if at == ReleaseAt::DuringEdit {
                release(&terminal, &gateway, false, changed).await;
            }
            terminal.keys(tail);
            terminal.keys(b"\r");
            terminal.until("unsaved");
            if at == ReleaseAt::AfterEnter {
                release(&terminal, &gateway, false, changed).await;
            }
            assert_requests(&gateway, 2, 0);
            assert_eq!(home.lines(), 10, "{tag} before save");
            terminal.keys(b"s");
            terminal.until(if saved.is_some() {
                "设置未保存"
            } else {
                "设置已保存"
            });
            quit(terminal, child, &gateway).await;
            if let Some(name) = saved {
                let base = if changed && at == ReleaseAt::BeforeEdit {
                    "fp2"
                } else {
                    "fp1"
                };
                assert_eq!(
                    *gateway.saves.lock().unwrap(),
                    [json!({"base": base, "document": document(name)})],
                    "{tag}"
                );
                assert_eq!(home.lines(), 10, "{tag}");
            } else {
                assert_eq!(home.lines(), 25, "{tag}");
            }
            assert_requests(&gateway, 2, usize::from(saved.is_some()));
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn a_conflicting_save_keeps_the_edit_until_explicit_reload() {
    let (home, terminal, child, gateway) = open_cached("conflict", 112, Reply::Conflict).await;
    terminal.keys(b"/name\r\r");
    terminal.until("Ctrl+U 清空");
    terminal.keys(b"\x15alpha9\x1b[D");
    terminal.until("9");
    release(&terminal, &gateway, false, true).await;
    terminal.keys(b"R\r");
    terminal.until("unsaved");
    assert_requests(&gateway, 2, 0);
    terminal.keys(b"s");
    terminal.until("按 R 重新载入");
    assert_requests(&gateway, 2, 1);
    assert_eq!(
        *gateway.saves.lock().unwrap(),
        [json!({"base": "fp1", "document": document("alphaR9")})]
    );
    terminal.keys(b"\r");
    let editor = terminal.until("Ctrl+U 清空");
    assert!(editor.contains("alphaR9"), "editor after 409: {editor}");
    terminal.keys(b"\x1b");
    terminal.until("编辑");
    terminal.keys(b"R");
    terminal.until("放弃");
    assert_requests(&gateway, 2, 1);
    terminal.keys(b"\r");
    let output = terminal.until("reloaded.yaml");
    assert!((output + &terminal.observe(Duration::from_millis(100))).contains("remote"));
    terminal.keys(b"/name\r\r");
    terminal.until("Ctrl+U 清空");
    terminal.keys(b"\x15final\r");
    terminal.until("unsaved");
    assert_requests(&gateway, 3, 1);
    terminal.keys(b"s");
    terminal.until(STALE);
    quit(terminal, child, &gateway).await;
    assert_eq!(
        gateway.saves.lock().unwrap()[1],
        json!({"base": "fp2", "document": document("final")})
    );
    assert_eq!(home.lines(), 10);
    assert_requests(&gateway, 3, 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn a_failed_refresh_is_visible_and_the_editor_can_be_cancelled() {
    let (home, terminal, child, gateway) = open_cached("read-error", 112, Reply::ReadError).await;
    terminal.keys(b"/max_input_lines\r\r");
    terminal.until("Ctrl+U 清空");
    terminal.keys(b"\x1525");
    gateway.release_refresh.add_permits(1);
    permit(&gateway.refresh_sent).await;
    terminal.until("载入设置失败");
    terminal.keys(b"\x1b");
    terminal.until("Esc");
    terminal.keys(b"s");
    quit(terminal, child, &gateway).await;
    assert_eq!(home.lines(), 10);
    assert_requests(&gateway, 2, 0);
}
