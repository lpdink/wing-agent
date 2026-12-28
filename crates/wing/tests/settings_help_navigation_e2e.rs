//! Replay the real settings entry points through an isolated PTY and gateway.
#![cfg(unix)]

use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;

use futures_util::StreamExt;
use regex::Regex;
use tokio::net::TcpStream;
use tokio::sync::Notify;
use unicode_width::UnicodeWidthChar;

mod common;

use common::e2e::{
    read_request, request_path, send_connected, send_json, start_fake_gateway, upgrade_websocket,
    wing_command,
};
use common::pty::{openpty_pair, read_written, write_all};

#[derive(Clone)]
struct Fixture {
    setup: bool,
    requests: Arc<Mutex<Vec<String>>>,
    websocket_closed: Arc<Notify>,
}

async fn serve(mut tcp: TcpStream, fixture: Fixture) {
    let mut buf = Vec::new();
    let problems = if fixture.setup {
        r#"[{"path":"providers","kind":"empty_list","message":"fixture needs providers"}]"#
    } else {
        "[]"
    };
    while let Some((head, _)) = read_request(&mut tcp, &mut buf).await {
        fixture
            .requests
            .lock()
            .unwrap()
            .push(head.lines().next().unwrap().into());
        let reply = match request_path(&head) {
            "/ws" => {
                let mut ws = upgrade_websocket(tcp, &head).await.unwrap();
                send_connected(&mut ws, "settings-help").await.unwrap();
                while let Some(Ok(message)) = ws.next().await {
                    if message.is_text() || message.is_binary() {
                        fixture.requests.lock().unwrap().push("WS application message".into());
                    }
                }
                fixture.websocket_closed.notify_one();
                return;
            }
            "/api/settings/status" => format!(
                r#"{{"valid":{},"setup_mode":{},"problems":{problems}}}"#,
                !fixture.setup, fixture.setup,
            ),
            "/api/settings/schema" => r#"{"version":"test","root":{"key":"","path":"","title":"Gateway","doc":"","kind":"object"},"config_path":"fixture","groups":[]}"#.into(),
            "/api/settings/get" => format!(
                r#"{{"values":{{}},"fingerprint":"fixture","config_path":"fixture","setup_mode":{},"problems":{problems}}}"#,
                fixture.setup,
            ),
            "/api/health" => r#"{"service":"wing-gateway","status":"ok","version":"test","uptime":1}"#.into(),
            "/api/commands" => r#"{"commands":[]}"#.into(),
            "/api/agent/resolve" => include_str!("../../wing-api-client/tests/fixtures/resolved_agent_v2.json").into(),
            _ => r#"{"error":"unexpected fixture request"}"#.into(),
        };
        if send_json(&mut tcp, &reply).await.is_err() {
            return;
        }
    }
}

const WIDTH: usize = 80;
const HEIGHT: usize = 24;
const SAVE_NOTE: &str = "改动只在按 s 保存后才落盘。";
const LAST_ENTRY: &str = "返回（不选）";

/// Replay the position and clear commands emitted by the crossterm backend.
/// SGR, private mode commands and OSC never write cells in this fixture.
fn screen(bytes: &[u8]) -> Vec<String> {
    static TOKEN: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"\x1b(?:\[([0-?]*)[ -/]*([@-~])|\][^\x07\x1b]*(?:\x07|\x1b\\)|[=>])|[^\x1b]+")
            .unwrap()
    });
    let mut cells = [[' '; WIDTH]; HEIGHT];
    let (mut x, mut y) = (0usize, 0usize);
    for token in TOKEN.captures_iter(&String::from_utf8_lossy(bytes)) {
        let text = &token[0];
        if let Some(command) = token.get(2) {
            let mut args = token[1].split(';').map(|n| n.parse::<usize>().unwrap_or(1));
            let first = args.next().unwrap_or(1).saturating_sub(1);
            match command.as_str() {
                "H" => (y, x) = (first, args.next().unwrap_or(1).saturating_sub(1)),
                "G" => x = first,
                "d" => y = first,
                "J" if token.get(1).is_some_and(|param| param.as_str() == "2") => {
                    cells.fill([' '; WIDTH])
                }
                _ => {}
            }
        } else if !text.starts_with('\x1b') {
            for c in text.chars() {
                match c {
                    '\r' => x = 0,
                    '\n' => y += 1,
                    _ => {
                        let width = c.width().unwrap_or(0);
                        if width > 0 && y < HEIGHT && x + width <= WIDTH {
                            cells[y][x] = c;
                            cells[y][x + 1..x + width].fill('\0');
                            x += width;
                        }
                    }
                }
            }
        }
    }
    cells
        .iter()
        .map(|row| row.iter().filter(|&&c| c != '\0').collect())
        .collect()
}

fn help_rows(frame: &[String], setup: bool) -> Option<Vec<String>> {
    let (top, bottom, left, width) = if setup {
        (1, 21, 1, 78)
    } else {
        (3, 20, 3, 74)
    };
    let lines: Vec<String> = frame[top..=bottom]
        .iter()
        .map(|line| {
            let mut x = 0;
            line.chars()
                .filter(|c| {
                    let inside = x >= left && x < left + width;
                    x += c.width().unwrap_or(0);
                    inside
                })
                .collect()
        })
        .collect();
    lines[0].starts_with("┌ 帮助").then_some(lines)
}

struct Pty {
    master: OwnedFd,
    output: Vec<u8>,
}

impl Pty {
    fn send(&self, keys: &[u8]) {
        write_all(self.master.as_raw_fd(), keys);
    }

    fn wait_for(&mut self, predicate: impl Fn(&[String]) -> bool) {
        let output = read_written(self.master.as_raw_fd(), Duration::from_secs(5), |chunk| {
            let frame = screen(&[self.output.as_slice(), chunk].concat());
            predicate(&frame)
        });
        self.output.extend(output);
        let frame = screen(&self.output);
        assert!(predicate(&frame), "{}", frame.join("\n"));
    }
}

#[tokio::test]
async fn help_navigation_in_setup_and_session_settings_has_no_outbound_actions() {
    for setup in [true, false] {
        let trace = Arc::default();
        let websocket_closed = Arc::<Notify>::default();
        let (home, port) = start_fake_gateway(
            "wing-settings-help",
            if setup { "setup" } else { "session" },
            Fixture {
                setup,
                requests: Arc::clone(&trace),
                websocket_closed: Arc::clone(&websocket_closed),
            },
            serve,
        )
        .await;
        let _home = ScratchHome(home.clone());
        std::fs::create_dir_all(home.join("tui")).unwrap();
        std::fs::write(home.join("tui/config.yaml"), "rendering:\n  images: off\n").unwrap();
        let (master, slave) = openpty_pair();
        let (master, slave) =
            unsafe { (OwnedFd::from_raw_fd(master), OwnedFd::from_raw_fd(slave)) };
        let size = libc::winsize {
            ws_row: HEIGHT as u16,
            ws_col: WIDTH as u16,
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
        let port = port.to_string();
        let mut command = wing_command(&["tui", "--host", "127.0.0.1", "--port", &port], &home);
        command
            .env_clear()
            .env("HOME", &home)
            .env("WING_HOME", &home)
            .env("TMPDIR", &home)
            .env("TERM", "xterm-256color")
            .env("LANG", "C.UTF-8")
            .current_dir(&home)
            .stdin(slave.try_clone().unwrap())
            .stdout(slave);
        if setup {
            command.env("SSH_TTY", "fixture");
        }
        // crossterm can open /dev/tty when asking for the terminal size.
        unsafe {
            command.pre_exec(|| {
                if libc::setsid() < 0 || libc::ioctl(0, libc::TIOCSCTTY as _, 0) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let child = command.spawn().unwrap();
        let live_trace = Arc::clone(&trace);
        let (master, mut expected) = tokio::task::spawn_blocking(move || {
            let mut pty = Pty {
                master,
                output: Vec::new(),
            };
            if !setup {
                pty.wait_for(|frame| frame[0].contains("Resolved Draft Model"));
                pty.send(b"/settings\r");
            }
            pty.wait_for(|frame| frame.iter().any(|row| row.contains("Settings ── fixture")));
            let before = live_trace.lock().unwrap().clone();
            let bottom = |frame: &[String]| {
                help_rows(frame, setup).is_some_and(|rows| {
                    rows[0].contains("-35/35")
                        && rows[1].contains(SAVE_NOTE)
                        && rows.iter().any(|row| row.contains(LAST_ENTRY))
                })
            };
            let top = |frame: &[String]| {
                help_rows(frame, setup).is_some_and(|rows| {
                    rows[0].contains("PgUp/PgDn Esc/? 1-")
                        && rows[1].contains(SAVE_NOTE)
                        && rows.iter().any(|row| row.contains("切栏（左栏分组"))
                })
            };
            pty.send(b"?\x1b[F");
            pty.wait_for(bottom);
            pty.send(b"\x1b[H");
            pty.wait_for(top);
            let middle = |frame: &[String], range: &str| {
                help_rows(frame, setup).is_some_and(|rows| {
                    rows[0].contains(range) && rows.iter().any(|row| row.contains("双击退出 TUI"))
                })
            };
            pty.send(b"sdR\r\x1b[6~");
            if !setup {
                pty.wait_for(|frame| middle(frame, "16-30/35"));
                pty.send(b"\x1b[6~");
            }
            pty.wait_for(bottom);
            pty.send(b"\x1b[5~");
            if !setup {
                pty.wait_for(|frame| middle(frame, "6-20/35"));
                pty.send(b"\x1b[5~");
            }
            pty.wait_for(top);
            pty.send(b"?");
            pty.wait_for(|frame| {
                help_rows(frame, setup).is_none()
                    && frame.iter().any(|row| row.contains("Settings ── fixture"))
            });
            assert_eq!(*live_trace.lock().unwrap(), before);
            pty.send(b"?\x03\x03");
            let left_alt_screen =
                |data: &[u8]| data.windows(8).any(|window| window == b"\x1b[?1049l");
            let output = read_written(
                pty.master.as_raw_fd(),
                Duration::from_secs(5),
                left_alt_screen,
            );
            assert!(left_alt_screen(&output), "TUI did not restore the terminal");
            (pty.master, before)
        })
        .await
        .unwrap();
        let output = tokio::time::timeout(Duration::from_secs(5), child.wait_with_output())
            .await
            .unwrap()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        drop(master);
        if setup {
            expected.push("GET /api/settings/get HTTP/1.1".into());
        } else {
            tokio::time::timeout(Duration::from_secs(5), websocket_closed.notified())
                .await
                .expect("fake gateway did not finish reading the session socket");
        }
        assert_eq!(*trace.lock().unwrap(), expected);
    }
}

struct ScratchHome(std::path::PathBuf);

impl Drop for ScratchHome {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}
