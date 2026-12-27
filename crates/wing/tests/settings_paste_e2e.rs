//! Replay terminal input through the setup wizard and the connected settings overlay.
#![cfg(unix)]

use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::path::PathBuf;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;

use futures_util::StreamExt;
use serde_json::{Value, json};
use tokio::net::TcpStream;

mod common;

use common::e2e::{
    read_request, request_path, send_connected, send_json, start_fake_gateway, upgrade_websocket,
    wing_command,
};
use common::pty::{openpty_pair, read_written, write_all};

#[derive(Clone, Copy, Debug)]
enum Entry {
    Setup,
    Connected,
}

#[derive(Clone, Copy, Debug)]
enum Input {
    Typed,
    Pasted,
}

struct Case {
    width: u16,
    field: &'static str,
    initial: &'static str,
    before: &'static [u8],
    text: &'static str,
    after: &'static str,
    expected: &'static str,
}

const CASES: [Case; 4] = [
    Case {
        width: 120,
        field: "base_url",
        initial: "http://old.invalid",
        before: b"\x15",
        text: "https://a.invalid/v1",
        after: "",
        expected: "https://a.invalid/v1",
    },
    Case {
        width: 80,
        field: "base_url",
        initial: "http://a/",
        before: b"",
        text: "team/",
        after: "v1",
        expected: "http://a/team/v1",
    },
    Case {
        width: 120,
        field: "name",
        initial: "aZ",
        before: b"\x1b[D",
        text: "甲qs",
        after: "b",
        expected: "a甲qsbZ",
    },
    Case {
        width: 100,
        field: "base_url",
        initial: "http://a/",
        before: b"",
        text: "v2",
        after: "",
        expected: "http://a/v2",
    },
];

#[derive(Default)]
struct Traffic {
    requests: Vec<String>,
    writes: Vec<Value>,
    ws_texts: Vec<String>,
}

#[derive(Clone)]
struct Gateway {
    entry: Entry,
    schema: String,
    state: String,
    traffic: Arc<Mutex<Traffic>>,
}

fn document(field: &str, value: &str) -> Value {
    json!({"providers": [{(field): value}]})
}

impl Gateway {
    fn new(entry: Entry, case: &Case) -> Self {
        let setup = matches!(entry, Entry::Setup);
        let node = |key: &str, path: &str, title: &str, kind: &str| json!({"key": key, "path": path, "title": title, "doc": "", "kind": kind});
        let mut field = node(
            case.field,
            &format!("providers[].{}", case.field),
            case.field,
            "str",
        );
        field["required"] = json!(true);
        let mut element = node("[]", "providers[]", "Provider", "object");
        element["children"] = json!([field]);
        let mut list = node("providers", "providers", "Providers", "list");
        list["element"] = element;
        let mut root = node("config", "config", "Gateway", "object");
        root["children"] = json!([list]);
        Self {
            entry,
            schema: json!({
                "version": "test", "root": root, "config_path": "fixture",
                "groups": [{"id": "providers", "title": "Providers", "members": ["providers"]}]
            })
            .to_string(),
            state: json!({
                "values": document(case.field, case.initial), "fingerprint": "fixture",
                "config_path": "fixture", "setup_mode": setup,
            })
            .to_string(),
            traffic: Arc::default(),
        }
    }
}

async fn handle_connection(mut stream: TcpStream, gateway: Gateway) {
    use tokio_tungstenite::tungstenite::Message;

    let mut buffer = Vec::new();
    while let Some((head, body)) = read_request(&mut stream, &mut buffer).await {
        let path = request_path(&head);
        gateway.traffic.lock().unwrap().requests.push(path.into());
        let response = match path {
            "/ws" => {
                let mut ws = upgrade_websocket(stream, &head).await.unwrap();
                send_connected(&mut ws, "settings-paste").await.unwrap();
                while let Some(Ok(message)) = ws.next().await {
                    if let Message::Text(text) = message {
                        gateway
                            .traffic
                            .lock()
                            .unwrap()
                            .ws_texts
                            .push(text.to_string());
                    }
                }
                return;
            }
            "/api/health" => {
                r#"{"service":"wing-gateway","status":"ok","version":"test","uptime":1}"#
            }
            "/api/settings/status" if matches!(gateway.entry, Entry::Setup) => {
                r#"{"valid":false,"setup_mode":true,"problems":[]}"#
            }
            "/api/settings/status" => r#"{"valid":true,"setup_mode":false,"problems":[]}"#,
            "/api/settings/schema" => &gateway.schema,
            "/api/settings/get" => &gateway.state,
            "/api/settings/set" => {
                let write = serde_json::from_slice(&body).unwrap();
                gateway.traffic.lock().unwrap().writes.push(write);
                r#"{"ok":false,"fingerprint":"fixture","warnings":[],"problems":[{"kind":"fixture","message":"Fixture declined save"}]}"#
            }
            "/api/commands" => r#"{"commands":[]}"#,
            "/api/agent/resolve" => {
                include_str!("../../wing-api-client/tests/fixtures/resolved_agent_v2.json")
            }
            _ => return,
        };
        if send_json(&mut stream, response).await.is_err() {
            return;
        }
    }
}

struct Home(PathBuf);

impl Drop for Home {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn await_screen(fd: &OwnedFd, markers: &[&str]) -> Vec<u8> {
    let ready = |bytes: &[u8]| markers.iter().any(|marker| contains(bytes, marker));
    let output = read_written(fd.as_raw_fd(), Duration::from_secs(5), ready);
    assert!(
        ready(&output),
        "waiting for {markers:?}: {}",
        String::from_utf8_lossy(&output)
    );
    output
}

fn contains(bytes: &[u8], marker: &str) -> bool {
    static CSI: LazyLock<regex::bytes::Regex> =
        LazyLock::new(|| regex::bytes::Regex::new(r"\x1b\[[0-?]*[ -/]*[@-~]").unwrap());
    let visible = if marker.starts_with('\x1b') {
        std::borrow::Cow::Borrowed(bytes)
    } else {
        CSI.replace_all(bytes, b"".as_slice())
    };
    visible
        .windows(marker.len())
        .any(|part| part == marker.as_bytes())
}

fn send(fd: &OwnedFd, bytes: &[u8]) {
    write_all(fd.as_raw_fd(), bytes);
}

fn paste(fd: &OwnedFd, text: &str) {
    send(fd, format!("\x1b[200~{text}\x1b[201~").as_bytes());
}

async fn replay(
    entry: Entry,
    input: Input,
    case: &'static Case,
    cancel: bool,
    reject: bool,
) -> Vec<Value> {
    let gateway = Gateway::new(entry, case);
    let traffic = gateway.traffic.clone();
    let tag = format!("{entry:?}-{input:?}-{}-{cancel}-{reject}", case.width);
    let (home, port) =
        start_fake_gateway("wing-settings-paste", &tag, gateway, handle_connection).await;
    let home = Home(home);
    std::fs::create_dir_all(home.0.join("tui")).unwrap();
    std::fs::write(
        home.0.join("tui/config.yaml"),
        "rendering:\n  images: off\n",
    )
    .unwrap();

    let (master, slave) = openpty_pair();
    let (master, slave) = unsafe {
        let size = libc::winsize {
            ws_row: 30,
            ws_col: case.width,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        assert_eq!(libc::fcntl(master, libc::F_SETFD, libc::FD_CLOEXEC), 0);
        assert_eq!(libc::ioctl(slave, libc::TIOCSWINSZ, &size), 0);
        (OwnedFd::from_raw_fd(master), OwnedFd::from_raw_fd(slave))
    };
    let mut cmd = wing_command(
        &["tui", "--host", "127.0.0.1", "--port", &port.to_string()],
        &home.0,
    );
    cmd.env_clear()
        .env("HOME", &home.0)
        .env("WING_HOME", &home.0)
        .env("TERM", "xterm-256color")
        .env("SSH_TTY", "fixture")
        .env("TOKIO_WORKER_THREADS", "2")
        .current_dir(&home.0);
    if let Some(profile) = std::env::var_os("LLVM_PROFILE_FILE") {
        cmd.env("LLVM_PROFILE_FILE", profile);
    }
    unsafe {
        cmd.pre_exec(|| {
            if libc::setsid() < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let child = cmd
        .stdin(slave.try_clone().unwrap())
        .stdout(slave)
        .spawn()
        .unwrap();
    let traffic_in_pty = traffic.clone();
    let pty = tokio::task::spawn_blocking(move || {
        let first_marker = match entry {
            Entry::Setup => "setup mode",
            Entry::Connected => "\x1b[?25h",
        };
        let first = await_screen(&master, &[first_marker]);
        assert!(
            contains(&first, "\x1b[?2004h"),
            "bracketed paste must be enabled"
        );
        if matches!(entry, Entry::Connected) {
            send(&master, b"/settings\r");
            await_screen(&master, &["Providers"]);
        }
        send(&master, format!("/{}\r\r", case.field).as_bytes());
        await_screen(&master, &["Esc 取消"]);
        if reject {
            paste(&master, "");
            paste(&master, "wrong\n\ts");
            await_screen(&master, &["只能粘贴单行文本"]);
        }
        send(&master, case.before);
        match input {
            Input::Typed => send(&master, case.text.as_bytes()),
            Input::Pasted => paste(&master, case.text),
        }
        send(&master, case.after.as_bytes());
        // Seeing this extra character proves the preceding terminal events have been handled.
        send(&master, b"\x1b[H~");
        await_screen(&master, &["~"]);
        assert!(
            traffic_in_pty.lock().unwrap().writes.is_empty(),
            "write before Enter"
        );
        send(&master, b"\x7f");
        send(&master, if cancel { b"\x1b" } else { b"\r" });
        let confirmed = await_screen(&master, &["s 保存", "必填"]);
        assert!(
            traffic_in_pty.lock().unwrap().writes.is_empty(),
            "write before s"
        );
        send(&master, b"s");
        if contains(&confirmed, "1 unsaved") {
            await_screen(&master, &["Fixture declined save"]);
        }
        send(&master, b"\x03\x03");
        let restored = await_screen(&master, &["\x1b[?2004l"]);
        assert!(contains(&restored, "\x1b[?1049l"));
        master
    });
    let (master, output) = tokio::join!(
        pty,
        tokio::time::timeout(Duration::from_secs(25), child.wait_with_output())
    );
    let _master = master.unwrap();
    let output = output.expect("TUI did not exit").unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );

    let traffic = traffic.lock().unwrap();
    assert_eq!(
        traffic.requests.iter().filter(|p| *p == "/ws").count(),
        usize::from(matches!(entry, Entry::Connected))
    );
    assert!(
        traffic.ws_texts.is_empty(),
        "unexpected WS traffic: {:?}",
        traffic.ws_texts
    );
    assert!(
        traffic.requests.iter().all(|path| matches!(
            path.as_str(),
            "/ws"
                | "/api/health"
                | "/api/settings/status"
                | "/api/settings/schema"
                | "/api/settings/get"
                | "/api/settings/set"
                | "/api/commands"
                | "/api/agent/resolve"
        )),
        "unexpected requests: {:?}",
        traffic.requests
    );
    traffic.writes.clone()
}

async fn check_matrix(input: Input) {
    let mut failures = Vec::new();
    for entry in [Entry::Setup, Entry::Connected] {
        for case in &CASES {
            let actual = replay(entry, input, case, false, false).await;
            let expected =
                [json!({"base": "fixture", "document": document(case.field, case.expected)})];
            if actual != expected {
                failures.push(format!(
                    "{entry:?} width {}: expected {expected:?}, got {actual:?}",
                    case.width
                ));
            }
        }
    }
    assert!(failures.is_empty(), "{input:?}:\n{}", failures.join("\n"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn typing_requires_explicit_confirmation_and_save() {
    check_matrix(Input::Typed).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn bracketed_paste_matches_typing_in_both_settings_editors() {
    check_matrix(Input::Pasted).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn multiline_paste_is_visible_and_can_be_followed_by_a_valid_edit_or_cancel() {
    static CASE: Case = Case {
        width: 100,
        field: "name",
        initial: "aZ",
        before: b"\x1b[D",
        text: " e\u{301} /qs ",
        after: "b",
        expected: "a e\u{301} /qs bZ",
    };
    let case = &CASE;
    for entry in [Entry::Setup, Entry::Connected] {
        assert!(
            replay(entry, Input::Pasted, case, true, true)
                .await
                .is_empty()
        );
        assert_eq!(
            replay(entry, Input::Pasted, case, false, true).await,
            [json!({"base": "fixture", "document": document(case.field, case.expected)})]
        );
    }
}
