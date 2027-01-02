//! Real composer frames and send requests from a pseudo-terminal and a loopback gateway.

#![cfg(unix)]

use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use regex::Regex;
use serde_json::{Value, json};
use tokio::net::TcpStream;
use tokio::process::Child;
use tokio::sync::Notify;

#[path = "common/e2e.rs"]
#[allow(dead_code)]
mod e2e;
#[path = "common/pty.rs"]
#[allow(dead_code)]
mod pty;

use e2e::{
    read_request, request_path, send_connected, send_json, send_json_with_status,
    start_fake_gateway, upgrade_websocket, wait_for_ws_disconnect, wing_command,
};
use pty::{openpty_pair, read_written, write_all};

#[derive(Default)]
struct Sends {
    contents: Mutex<Vec<String>>,
    unexpected: Mutex<Vec<String>>,
    received: Notify,
}

async fn serve(mut stream: TcpStream, sends: Arc<Sends>) {
    let mut buffer = Vec::new();
    while let Some((head, body)) = read_request(&mut stream, &mut buffer).await {
        let reply = match request_path(&head) {
            "/ws" => {
                let mut ws = upgrade_websocket(stream, &head).await.unwrap();
                send_connected(&mut ws, "composer-grapheme").await.unwrap();
                wait_for_ws_disconnect(ws).await;
                return;
            }
            "/api/health" => {
                json!({"service":"wing-gateway","status":"ok","version":"test","uptime":1})
            }
            "/api/settings/status" => json!({"valid":true,"setup_mode":false,"problems":[]}),
            "/api/commands" => json!({"commands":[]}),
            "/api/agent/resolve" => serde_json::from_str(include_str!(
                "../../wing-api-client/tests/fixtures/resolved_agent_v2.json"
            ))
            .unwrap(),
            "/api/session/create" => {
                let body: Value = serde_json::from_slice(&body).unwrap();
                json!({"session_id":body["session_id"],"template_name":"draft-default","backend":"file"})
            }
            "/api/session/subscribe" | "/api/session/unsubscribe" | "/api/session/abort" => {
                json!({"ok":true})
            }
            "/api/session/send" => {
                let body: Value = serde_json::from_slice(&body).unwrap();
                sends
                    .contents
                    .lock()
                    .unwrap()
                    .push(body["content"].as_str().unwrap().to_owned());
                sends.received.notify_one();
                json!({"ok":true,"request_id":body["request_id"]})
            }
            "/api/session/info" => {
                let _ = send_json_with_status(&mut stream, "404 Not Found", "{}").await;
                continue;
            }
            path => {
                sends.unexpected.lock().unwrap().push(path.to_owned());
                let _ = send_json_with_status(&mut stream, "404 Not Found", "{}").await;
                return;
            }
        };
        if send_json(&mut stream, &reply.to_string()).await.is_err() {
            return;
        }
    }
}

struct Scratch(PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct Terminal {
    master: Arc<OwnedFd>,
    child: Child,
    sends: Arc<Sends>,
    _scratch: Scratch,
}

impl Terminal {
    async fn launch(tag: &str, columns: u16) -> Self {
        let sends = Arc::new(Sends::default());
        let (home, port) = start_fake_gateway("wing-composer", tag, sends.clone(), serve).await;
        let scratch = Scratch(home);
        let home = &scratch.0;
        for subdir in ["home", "tui", "workspace"] {
            std::fs::create_dir(home.join(subdir)).unwrap();
        }
        std::fs::write(home.join("tui/config.yaml"), "rendering:\n  images: off\n").unwrap();
        let (master, slave) = openpty_pair();
        let (master, slave) =
            unsafe { (OwnedFd::from_raw_fd(master), OwnedFd::from_raw_fd(slave)) };
        for fd in [&master, &slave] {
            assert_eq!(
                unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) },
                0
            );
        }
        resize(&slave, columns);

        let mut command = wing_command(
            &["tui", "--host", "127.0.0.1", "--port", &port.to_string()],
            home,
        );
        command
            .env_clear()
            .env("HOME", home.join("home"))
            .env("WING_HOME", home)
            .env("TERM", "xterm-256color")
            .env("PATH", home.join("home"))
            .current_dir(home.join("workspace"))
            .stdin(slave.try_clone().unwrap())
            .stderr(slave.try_clone().unwrap())
            .stdout(slave);
        unsafe {
            command.pre_exec(|| {
                if libc::setsid() == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let terminal = Self {
            master: Arc::new(master),
            child: command.spawn().unwrap(),
            sends,
            _scratch: scratch,
        };
        terminal.read_until(|text| text.contains("\x1b[?25h")).await;
        terminal
    }

    fn write(&self, input: &str) {
        write_all(self.master.as_raw_fd(), input.as_bytes());
    }

    fn set_columns(&self, columns: u16) {
        resize(&self.master, columns);
        let pid = self.child.id().unwrap() as libc::pid_t;
        assert_eq!(unsafe { libc::kill(pid, libc::SIGWINCH) }, 0);
    }

    async fn read_until(&self, ready: impl Fn(&str) -> bool + Send + 'static) -> String {
        let master = self.master.clone();
        tokio::task::spawn_blocking(move || {
            let bytes = read_written(master.as_raw_fd(), Duration::from_secs(10), |bytes| {
                ready(&String::from_utf8_lossy(bytes))
            });
            let text = String::from_utf8_lossy(&bytes).into_owned();
            assert!(ready(&text), "no matching terminal output: {text:?}");
            text
        })
        .await
        .unwrap()
    }

    async fn frame(&self, marker: &str) -> String {
        let marker = marker.to_owned();
        self.read_until(move |text| {
            if marker.is_empty() {
                return cursor(text).is_some();
            }
            draw_complete(text, &marker)
        })
        .await
    }

    async fn submit(self) -> Vec<String> {
        self.write("\r");
        tokio::time::timeout(Duration::from_secs(10), self.sends.received.notified())
            .await
            .expect("no send request");
        self.write("\x03\x03");
        let final_output = self.read_until(|text| text.contains("\x1b[?1049l")).await;
        assert!(
            !final_output.contains("\x1b]52;"),
            "unexpected copy request"
        );
        let output = tokio::time::timeout(Duration::from_secs(5), self.child.wait_with_output())
            .await
            .expect("TUI did not exit")
            .unwrap();
        assert!(output.status.success(), "{output:?}\n{final_output}");
        let unexpected = self.sends.unexpected.lock().unwrap();
        assert!(
            unexpected.is_empty(),
            "unexpected gateway requests: {unexpected:?}"
        );
        self.sends.contents.lock().unwrap().clone()
    }
}

fn resize(fd: &OwnedFd, columns: u16) {
    let size = libc::winsize {
        ws_row: 18,
        ws_col: columns,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    assert_eq!(
        unsafe { libc::ioctl(fd.as_raw_fd(), libc::TIOCSWINSZ, &size) },
        0
    );
}

// Crossterm finishes a drawn frame with a cursor-position command.
fn cursor(text: &str) -> Option<(u16, u16)> {
    static CUP: std::sync::LazyLock<Regex> =
        std::sync::LazyLock::new(|| Regex::new(r"\x1b\[(\d+);(\d+)H\z").unwrap());
    CUP.captures(text)
        .map(|m| (m[1].parse().unwrap(), m[2].parse().unwrap()))
}

fn draw_complete(text: &str, marker: &str) -> bool {
    // Crossterm resets attributes after drawing cells. A CUP inside the diff can end a PTY read too.
    text.rsplit_once("\x1b[0m").is_some_and(|(draw, tail)| {
        draw.contains(marker) && tail.starts_with("\x1b[") && cursor(tail).is_some()
    })
}

#[test]
fn a_split_at_a_cell_move_is_not_a_complete_frame() {
    let first_read = "aaaaaaaaaaaaaaaaaaaa👩‍💻\x1b[15;28H";
    assert!(!draw_complete(first_read, "aaa"));
    assert!(draw_complete(
        &format!("{first_read}Z\x1b[0m\x1b[15;29H"),
        "aaa"
    ));
}

fn drawn_at(text: &str, cells: &str) -> Option<(u16, u16)> {
    let pattern = format!(
        r"\x1b\[(\d+);(\d+)H((?:[│ ]|\x1b\[[0-9;]*m)*){}",
        regex::escape(cells)
    );
    let draw = Regex::new(&pattern).unwrap();
    let m = draw.captures(text)?;
    // A row can be written from the preceding border with SGR changes and leading spaces.
    let padding = m[3].chars().filter(|&c| c == ' ' || c == '│').count() as u16;
    Some((
        m[1].parse().unwrap(),
        m[2].parse::<u16>().unwrap() + padding,
    ))
}

#[tokio::test]
async fn clicking_each_cell_and_the_following_letter_edits_at_the_drawn_position() {
    let mut results = Vec::new();
    for (sample, symbol) in ["⚠️", "👩‍💻", "界", "✅"].into_iter().enumerate() {
        for offset in 0..3 {
            let term = Terminal::launch(&format!("click-{sample}-{offset}"), 40).await;
            term.write(&format!("\x1b[200~A{symbol}BC\x1b[201~"));
            let frame = term.frame("BC").await;
            assert!(frame.contains(&format!("A{symbol}")), "{frame:?}");
            let (row, b) = drawn_at(&frame, "BC").expect("B follows a wide drawn cell");
            let col = b - 2 + offset;
            term.write(&format!("\x1b[<0;{col};{row}M\x1b[<0;{col};{row}m"));
            let clicked = term.frame("").await;
            assert!(term.sends.contents.lock().unwrap().is_empty());
            assert!(!clicked.contains("\x1b]52;"), "a click requested a copy");
            term.write("!");
            let edited = term.frame("!").await;
            assert!(!edited.contains("\x1b]52;"), "a click requested a copy");
            let contents = term.submit().await;
            let expected = if offset == 2 {
                format!("A{symbol}!BC")
            } else {
                format!("A!{symbol}BC")
            };
            results.push((
                symbol,
                offset,
                cursor(&frame),
                cursor(&clicked),
                contents,
                expected,
                row,
                b,
            ));
        }
    }
    let failures: Vec<_> = results
        .iter()
        .filter(|(_, offset, tail, click, contents, expected, row, b)| {
            *tail != Some((*row, b + 2))
                || *click != Some((*row, b - 2 + 2 * u16::from(*offset == 2)))
                || contents.as_slice() != [expected.as_str()]
        })
        .collect();
    assert!(
        failures.is_empty(),
        "(symbol, offset, end caret, click caret, sends, expected, B row, B col): {failures:#?}"
    );
}

fn wrapping_frame_matches(frame: &str, head: &str, symbol: &str, wrapped: bool) -> bool {
    let prompt = format!(
        r"\x1b\[(\d+);(\d+)H(?:\x1b\[[0-9;]*m)*❯ (?:\x1b\[[0-9;]*m)*{}",
        regex::escape(head)
    );
    let prompt = Regex::new(&prompt).unwrap();
    let Some(position) = prompt.captures(frame) else {
        return false;
    };
    let y: u16 = position[1].parse().unwrap();
    let x = position[2].parse::<u16>().unwrap() + 2;
    let (tail_y, tail_x) = if wrapped {
        (y + 1, x)
    } else {
        (y, x + head.len() as u16 + 2)
    };
    frame.contains(&format!("{head}{symbol}"))
        && drawn_at(frame, "Z") == Some((tail_y, tail_x))
        && cursor(frame) == Some((tail_y, tail_x + 1))
}

#[tokio::test]
async fn narrow_frames_keep_the_symbol_and_tail_through_a_resize_round_trip() {
    let mut failures = Vec::new();
    for (sample, (prefix, symbol)) in [(19, "⚠️"), (20, "⚠️"), (20, "👩‍💻"), (20, "界")]
        .into_iter()
        .enumerate()
    {
        let term = Terminal::launch(&format!("wrap-{sample}"), 30).await;
        let head = "a".repeat(prefix);
        let draft = format!("{head}{symbol}Z");
        term.write(&format!("\x1b[200~{draft}\x1b[201~"));
        for (phase, columns) in [
            ("initial", 30),
            ("widen", 40),
            ("narrow", 30),
            ("restore", 40),
        ] {
            if phase != "initial" {
                term.set_columns(columns);
            }
            let frame = term.frame(&head).await;
            if !wrapping_frame_matches(&frame, &head, symbol, columns == 30 && prefix == 20) {
                failures.push(format!("{phase} ({columns} columns) {draft:?}: {frame:?}"));
            }
        }
        let contents = term.submit().await;
        assert_eq!(contents, [draft]);
    }
    assert!(
        failures.is_empty(),
        "incorrect terminal frames:\n{}",
        failures.join("\n")
    );
}
