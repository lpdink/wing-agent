//! Linux Ctrl+V through a real TUI, synthetic clipboard helpers, and a loopback gateway.

#![cfg(target_os = "linux")]

#[allow(dead_code)]
#[path = "common/e2e.rs"]
mod e2e;
#[allow(dead_code)]
#[path = "common/pty.rs"]
mod pty;

use std::fs;
use std::io::Cursor;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use e2e::{
    read_request, request_path, send_connected, send_json, start_fake_gateway, upgrade_websocket,
    wait_for_ws_disconnect, wing_command,
};
use image::{DynamicImage, ImageFormat, Rgb, RgbImage};
use pty::{openpty_pair, read_written, write_all};
use serde_json::{Value, json};
use tokio::net::TcpStream;
use tokio::process::Child;
use tokio::sync::Notify;
use tokio::time::timeout;

const LIST: &str = "wl-paste --list-types";
const TEXT: &str = "wl-paste --no-newline --type text";
const PNG: &str = "wl-paste --no-newline --type image/png";
const EMPTY: &str = "Clipboard has no text or image";
const PREFIX: &str = "BEFORE|";
const SUFFIX: &str = "|AFTER";
const BUDGET: Duration = Duration::from_secs(10);

#[derive(Default, Debug)]
struct Requests {
    creates: usize,
    sends: Vec<Value>,
    uploads: Vec<Vec<u8>>,
    unexpected: Vec<String>,
}

#[derive(Default)]
struct Gateway {
    requests: Mutex<Requests>,
    sent: Notify,
}

async fn handle_connection(mut stream: TcpStream, gateway: Arc<Gateway>) {
    let mut buffer = Vec::new();
    while let Some((head, body)) = read_request(&mut stream, &mut buffer).await {
        let path = request_path(&head);
        let response = match path {
            "/ws" => {
                let mut ws = upgrade_websocket(stream, &head).await.unwrap();
                send_connected(&mut ws, "wayland-paste-pty").await.unwrap();
                wait_for_ws_disconnect(ws).await;
                return;
            }
            "/api/health" => {
                r#"{"service":"wing-gateway","status":"ok","version":"test","uptime":1}"#.into()
            }
            "/api/commands" => r#"{"commands":[]}"#.into(),
            "/api/settings/status" => {
                r#"{"valid":true,"setup_mode":false,"fingerprint":"fixture","problems":[]}"#.into()
            }
            "/api/agent/resolve" => {
                include_str!("../../wing-api-client/tests/fixtures/resolved_agent_v2.json").into()
            }
            "/api/session/create" => {
                let request: Value = serde_json::from_slice(&body).unwrap();
                gateway.requests.lock().unwrap().creates += 1;
                json!({"session_id":request["session_id"], "template_name":"default", "backend":"file"})
                    .to_string()
            }
            "/api/session/subscribe" | "/api/session/unsubscribe" => r#"{"ok":true}"#.into(),
            "/api/session/info" => json!({
                "model":"fixture", "api_url":"", "tools":[], "total_tokens":0,
                "context_window_tokens":128000, "thinking":false, "yolo":false,
                "status":"working", "context_stats":{"message_count":0,"total_tokens":0}
            })
            .to_string(),
            "/api/session/media" => {
                let len = body.len();
                gateway.requests.lock().unwrap().uploads.push(body);
                json!({"ok":true,"media":{"id":"fixture-image","mime":"image/jpeg",
                    "bytes":len,"width":4,"height":2}})
                .to_string()
            }
            "/api/session/send" => {
                let request: Value = serde_json::from_slice(&body).unwrap();
                let response = json!({"ok":true,"request_id":request["request_id"]});
                gateway.requests.lock().unwrap().sends.push(request);
                response.to_string()
            }
            _ => {
                gateway
                    .requests
                    .lock()
                    .unwrap()
                    .unexpected
                    .push(path.into());
                return;
            }
        };
        if send_json(&mut stream, &response).await.is_err() {
            return;
        }
        if path == "/api/session/send" {
            gateway.sent.notify_one();
        }
    }
}

struct Scratch(PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct Tui {
    master: OwnedFd,
    child: Child,
    gateway: Arc<Gateway>,
    scratch: Scratch,
    tag: String,
}

impl Tui {
    async fn start(tag: &str, listing: Option<&str>, untyped: &[u8]) -> Self {
        let gateway = Arc::new(Gateway::default());
        let (root, port) = start_fake_gateway(
            "wing-wayland-paste",
            tag,
            Arc::clone(&gateway),
            handle_connection,
        )
        .await;
        let scratch = Scratch(root);
        let root = &scratch.0;
        for dir in ["os-home", "bin", "workspace", "tui"] {
            fs::create_dir(root.join(dir)).unwrap();
        }
        fs::write(root.join("tui/config.yaml"), "rendering:\n  images: off\n").unwrap();
        fs::write(root.join("untyped"), untyped).unwrap();
        if let Some(listing) = listing {
            fs::write(root.join("types"), listing).unwrap();
            write_tool(
                root,
                "wl-paste",
                r#"#!/bin/sh
printf 'wl-paste %s\n' "$*" >> "$WING_HOME/calls"
case "$*" in
    --list-types) exec /bin/cat "$WING_HOME/types" ;;
    --no-newline) exec /bin/cat "$WING_HOME/untyped" ;;
    '--no-newline --type text')
        if [ -f "$WING_HOME/text" ]; then exec /bin/cat "$WING_HOME/text"; fi
        exit 1 ;;
    '--no-newline --type image/png')
        if [ -f "$WING_HOME/picture" ]; then exec /bin/cat "$WING_HOME/picture"; fi
        exit 1 ;;
    *) exit 2 ;;
esac
"#,
            );
        }
        write_tool(
            root,
            "xclip",
            r#"#!/bin/sh
printf 'xclip %s\n' "$*" >> "$WING_HOME/calls"
case "$*" in
    '-selection clipboard -t TARGETS -o') printf 'UTF8_STRING\n' ;;
    '-selection clipboard -o') printf 'X11_ONLY' ;;
    *) exit 2 ;;
esac
"#,
        );
        let (master, slave) = openpty_pair();
        // Keep the master out of the child so closing it always hangs up the TUI.
        let (master, slave) =
            unsafe { (OwnedFd::from_raw_fd(master), OwnedFd::from_raw_fd(slave)) };
        let size = libc::winsize {
            ws_row: 30,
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
        let mut command = wing_command(
            &["tui", "--host", "127.0.0.1", "--port", &port.to_string()],
            root,
        );
        command
            .env_clear()
            .env("LANG", "C.UTF-8")
            .env("TERM", "xterm-256color")
            .env("HOME", root.join("os-home"))
            .env("WING_HOME", root)
            .env("TMPDIR", root)
            .env("PATH", root.join("bin"))
            .current_dir(root.join("workspace"))
            .stdin(slave.try_clone().unwrap())
            .stdout(slave.try_clone().unwrap())
            .stderr(slave);
        // A new session keeps the process away from the test runner's controlling terminal.
        unsafe {
            command.pre_exec(|| {
                if libc::setsid() < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let child = command.spawn().unwrap();
        let tui = Self {
            master,
            child,
            gateway,
            scratch,
            tag: tag.into(),
        };
        tui.wait_for("\x1b[?25h");
        tui
    }

    fn keys(&self, keys: &[u8]) {
        write_all(self.master.as_raw_fd(), keys);
    }

    fn enter_text(&self, text: &str) {
        self.keys(format!("\x1b[200~{text}\x1b[201~").as_bytes());
    }

    fn wait_for(&self, marker: &str) -> String {
        let marker_bytes = marker.as_bytes();
        let found = |out: &[u8]| out.windows(marker_bytes.len()).any(|w| w == marker_bytes);
        let output = read_written(self.master.as_raw_fd(), BUDGET, found);
        let rendered = String::from_utf8_lossy(&output);
        if !found(&output) {
            let end = rendered.floor_char_boundary(rendered.len().min(2400));
            panic!(
                "{}: no {marker:?} in terminal output starting with {:?}",
                self.tag,
                &rendered[..end]
            );
        }
        rendered.into_owned()
    }

    fn write_clipboard(&self, file: &str, content: impl AsRef<[u8]>) {
        fs::write(self.scratch.0.join(file), content).unwrap();
    }

    fn assert_calls(&self, expected: &[&str]) {
        let log = fs::read_to_string(self.scratch.0.join("calls")).unwrap();
        assert_eq!(log.lines().collect::<Vec<_>>(), expected, "{}", self.tag);
    }

    fn assert_unsent(&self) {
        let requests = self.gateway.requests.lock().unwrap();
        assert_eq!(requests.creates, 0, "{}: {requests:?}", self.tag);
        assert!(requests.sends.is_empty(), "{}: {requests:?}", self.tag);
        assert!(requests.uploads.is_empty(), "{}: {requests:?}", self.tag);
    }

    async fn submit_and_check(self, content: &str, picture: bool) {
        self.assert_unsent();
        self.keys(b"\r");
        timeout(BUDGET, self.gateway.sent.notified())
            .await
            .unwrap_or_else(|_| panic!("{}: no send acknowledgement", self.tag));
        let Self {
            master,
            mut child,
            gateway,
            scratch: _scratch,
            tag,
        } = self;
        drop(master);
        timeout(BUDGET, child.wait())
            .await
            .expect("PTY hangup must exit")
            .unwrap();
        let requests = gateway.requests.lock().unwrap();
        assert!(requests.unexpected.is_empty(), "{tag}: {requests:?}");
        assert_eq!(requests.creates, 1, "{tag}: {requests:?}");
        assert_eq!(requests.sends.len(), 1, "{tag}: {requests:?}");
        assert_eq!(requests.sends[0]["content"], content, "{tag}");
        if picture {
            assert_eq!(requests.uploads.len(), 1, "{tag}: {requests:?}");
            let upload = image::load_from_memory(&requests.uploads[0]).unwrap();
            assert_eq!((upload.width(), upload.height()), (4, 2));
            let media = requests.sends[0]["media"].as_array().unwrap();
            assert_eq!(media.len(), 1);
            assert_eq!(media[0]["id"], "fixture-image");
        } else {
            assert!(requests.uploads.is_empty(), "{tag}: {requests:?}");
            assert!(requests.sends[0]["media"].is_null(), "{tag}: {requests:?}");
        }
    }
}

fn write_tool(root: &Path, name: &str, script: &str) {
    let path = root.join("bin").join(name);
    fs::write(&path, script).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
}

fn with_gateway(test: impl std::future::Future<Output = ()>) {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap()
        .block_on(test);
}

#[test]
fn rejects_nontext_bytes_without_switching_to_x11() {
    let mut pdf = b"%PDF-1.7\n%\xff\xfe\n".to_vec();
    pdf.extend([b'X'; 256]);
    pdf.extend(b"\n%%EOF");
    let mut avif = b"\0\0\0\x18ftypavif".to_vec();
    avif.extend([0xff; 240]);
    for (tag, listing, untyped, calls) in [
        (
            "pdf",
            "application/pdf\n",
            pdf.as_slice(),
            &[LIST, TEXT][..],
        ),
        ("avif", "image/avif\n", avif.as_slice(), &[LIST, TEXT][..]),
        (
            "octets",
            "application/octet-stream\n",
            b"BINARY_ONLY_99",
            &[LIST, TEXT][..],
        ),
        (
            "failed-png",
            "image/png\n",
            b"UNREADABLE_PNG",
            &[LIST, PNG, TEXT][..],
        ),
        (
            "changed-type",
            "text/plain\n",
            b"CHANGED_TO_BINARY",
            &[LIST, TEXT][..],
        ),
    ] {
        with_gateway(async {
            let tui = Tui::start(tag, Some(listing), untyped).await;
            tui.enter_text(PREFIX);
            tui.wait_for(PREFIX);
            tui.keys(b"\x16");
            let frame = tui.wait_for(EMPTY);
            assert!(!frame.contains("Pasted text #"), "{tag}: {frame:?}");
            tui.assert_calls(calls);
            tui.enter_text(SUFFIX);
            tui.wait_for(SUFFIX);
            tui.submit_and_check("BEFORE||AFTER", false).await;
        });
        with_gateway(async {
            let tui = Tui::start(&format!("{tag}-empty"), Some(listing), untyped).await;
            tui.keys(b"\x16");
            tui.wait_for(EMPTY);
            tui.assert_calls(calls);
            // A rendered key after Enter proves the input loop processed the empty submission.
            let barrier = "EMPTY_ENTER_BARRIER";
            tui.keys(b"\r");
            tui.enter_text(barrier);
            tui.wait_for(barrier);
            tui.assert_unsent();
            tui.keys(&vec![0x7f; barrier.len()]);
            tui.write_clipboard("types", "text/plain\n");
            tui.write_clipboard("text", "RECOVERED");
            tui.keys(b"\x16");
            tui.wait_for("RECOVERED");
            let expected: Vec<_> = calls.iter().copied().chain([LIST, TEXT]).collect();
            tui.assert_calls(&expected);
            tui.submit_and_check("RECOVERED", false).await;
        });
    }
}

#[test]
fn preserves_text_empty_and_x11_controls() {
    for (tag, listing, text, shown, expected, calls) in [
        (
            "plain",
            Some("text/plain\n"),
            "TEXT_99",
            "TEXT_99",
            "TEXT_99",
            &[LIST, TEXT][..],
        ),
        (
            "avif-with-text",
            Some("image/avif\ntext/plain\n"),
            "TEXT_99",
            "TEXT_99",
            "TEXT_99",
            &[LIST, TEXT][..],
        ),
        (
            "failed-png-with-text",
            Some("image/png\ntext/plain\n"),
            "TEXT_99",
            "TEXT_99",
            "TEXT_99",
            &[LIST, PNG, TEXT][..],
        ),
        ("empty", Some(""), "", EMPTY, "", &[LIST, TEXT][..]),
        (
            "x11",
            None,
            "",
            "X11_ONLY",
            "X11_ONLY",
            &[
                "xclip -selection clipboard -t TARGETS -o",
                "xclip -selection clipboard -o",
            ][..],
        ),
        (
            "charset",
            Some("text/plain;charset=utf-8\n"),
            "中文\r\n合法�",
            "�",
            "中文\n合法�",
            &[LIST, TEXT][..],
        ),
    ] {
        with_gateway(async {
            let tui = Tui::start(tag, listing, text.as_bytes()).await;
            tui.write_clipboard("text", text);
            tui.enter_text(PREFIX);
            tui.wait_for(PREFIX);
            tui.keys(b"\x16");
            tui.wait_for(shown);
            tui.assert_calls(calls);
            tui.enter_text(SUFFIX);
            tui.wait_for(SUFFIX);
            tui.submit_and_check(&format!("{PREFIX}{expected}{SUFFIX}"), false)
                .await;
        });
    }
}

#[test]
fn supported_picture_wins_over_text_and_sends_one_attachment() {
    with_gateway(async {
        let tui = Tui::start("png-with-text", Some("image/png\ntext/plain\n"), b"TEXT_99").await;
        tui.write_clipboard("text", "TEXT_99");
        let mut png = Cursor::new(Vec::new());
        DynamicImage::ImageRgb8(RgbImage::from_pixel(4, 2, Rgb([20, 40, 120])))
            .write_to(&mut png, ImageFormat::Png)
            .unwrap();
        tui.write_clipboard("picture", png.into_inner());
        tui.enter_text(PREFIX);
        tui.wait_for(PREFIX);
        tui.keys(b"\x16");
        tui.wait_for("4×2");
        tui.assert_calls(&[LIST, PNG]);
        tui.enter_text(SUFFIX);
        tui.wait_for(SUFFIX);
        tui.submit_and_check("BEFORE||AFTER", true).await;
    });
}
