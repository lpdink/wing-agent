//! Clipboard copy uses the real TUI, a private PTY, and synthetic helpers.
#![cfg(target_os = "linux")]

use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::net::TcpStream;

#[path = "common/e2e.rs"]
#[allow(dead_code)]
mod e2e;
#[path = "common/pty.rs"]
#[allow(dead_code)]
mod pty;

const PRIMARY: &str = r#"#!/bin/bash
IFS= read -r -d '' text
printf 'wl-copy %s\n' "$text" >>calls
if [[ $text == AAAA ]]; then
    printf '%s\n' "$$" >a.pid
    IFS= read -r -t 4 _ <>gate || :
    [[ $A_RESULT == success ]] || exit 1
fi
printf '%s\n' "$text" >>writes
printf '%s' "$text" >clipboard
"#;
const FALLBACK: &str = r#"#!/bin/bash
IFS= read -r -d '' text
printf 'xclip %s\n' "$text" >>calls
printf '%s\n' "$text" >>writes
printf '%s' "$text" >clipboard
"#;

async fn handle_gateway(mut stream: TcpStream, requests: Arc<Mutex<Vec<String>>>) {
    let mut buffer = Vec::new();
    while let Some((head, _)) = e2e::read_request(&mut stream, &mut buffer).await {
        let path = e2e::request_path(&head);
        requests.lock().unwrap().push(path.to_owned());
        let response = match path {
            "/ws" => {
                let mut ws = e2e::upgrade_websocket(stream, &head).await.unwrap();
                e2e::send_connected(&mut ws, "clipboard-test")
                    .await
                    .unwrap();
                e2e::wait_for_ws_disconnect(ws).await;
                return;
            }
            "/api/settings/status" => {
                r#"{"valid":true,"setup_mode":false,"fingerprint":"fixture","problems":[]}"#
            }
            "/api/agent/resolve" => {
                include_str!("../../wing-api-client/tests/fixtures/resolved_agent_v2.json")
            }
            "/api/commands" => r#"{"commands":[]}"#,
            _ => return,
        };
        if e2e::send_json(&mut stream, response).await.is_err() {
            return;
        }
    }
}

struct Fixture {
    dir: PathBuf,
    gate: File,
}

impl Fixture {
    async fn start(tag: &str, requests: Arc<Mutex<Vec<String>>>) -> (Self, u16) {
        let (dir, port) =
            e2e::start_fake_gateway("wing-clipboard", tag, requests, handle_gateway).await;
        fs::create_dir(dir.join("tui")).unwrap();
        fs::write(dir.join("tui/config.yaml"), "rendering:\n  images: off\n").unwrap();
        fs::write(dir.join("clipboard"), "initial").unwrap();
        fs::write(dir.join("writes"), "").unwrap();
        for (name, script) in [("wl-copy", PRIMARY), ("xclip", FALLBACK)] {
            let path = dir.join(name);
            fs::write(&path, script).unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
        }
        let gate_path = dir.join("gate");
        let path = std::ffi::CString::new(gate_path.as_os_str().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o600) }, 0);
        let gate = OpenOptions::new()
            .read(true)
            .write(true)
            .open(gate_path)
            .unwrap();
        (Self { dir, gate }, port)
    }

    fn read(&self, name: &str) -> String {
        fs::read_to_string(self.dir.join(name)).unwrap()
    }

    fn release(&mut self) {
        writeln!(self.gate, "continue").unwrap();
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

fn terminal_pair() -> (OwnedFd, OwnedFd) {
    let (master, slave) = pty::openpty_pair();
    let size = libc::winsize {
        ws_row: 30,
        ws_col: 100,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    unsafe {
        assert_eq!(libc::fcntl(master, libc::F_SETFD, libc::FD_CLOEXEC), 0);
        assert_eq!(libc::ioctl(slave, libc::TIOCSWINSZ, &size), 0);
        (OwnedFd::from_raw_fd(master), OwnedFd::from_raw_fd(slave))
    }
}

fn contains(output: &[u8], marker: &[u8]) -> bool {
    output.windows(marker.len()).any(|part| part == marker)
}

fn read_until(pty: &OwnedFd, budget: Duration, marker: &[u8]) -> Vec<u8> {
    let output = pty::read_written(pty.as_raw_fd(), budget, |bytes| contains(bytes, marker));
    assert!(
        contains(&output, marker),
        "PTY missing {:?}: {:?}",
        String::from_utf8_lossy(marker),
        String::from_utf8_lossy(&output[..output.len().min(2048)])
    );
    output
}

fn select(pty: &OwnedFd, start: u16, end: u16) {
    // SGR button press, drag, release across one word of the 100x30 composer.
    let events = format!("\x1b[<0;{start};22M\x1b[<32;{end};22M\x1b[<0;{end};22m");
    pty::write_all(pty.as_raw_fd(), events.as_bytes());
}

async fn check_timeout(tag: &str, a_result: &str, copy_b: bool, stay_open: bool) {
    let requests = Arc::default();
    let (mut fixture, port) = Fixture::start(tag, Arc::clone(&requests)).await;
    let (master, slave) = terminal_pair();
    let port = port.to_string();
    let mut command = e2e::wing_command(
        &["tui", "--host", "127.0.0.1", "--port", &port],
        &fixture.dir,
    );
    command
        .env_clear()
        .env("HOME", &fixture.dir)
        .env("WING_HOME", &fixture.dir)
        .env("TMPDIR", &fixture.dir)
        .env("PATH", &fixture.dir)
        .env("TERM", "xterm-256color")
        .env("A_RESULT", a_result)
        .current_dir(&fixture.dir)
        .stdin(slave.try_clone().unwrap())
        .stderr(slave.try_clone().unwrap())
        .stdout(slave);
    // Keep the test runner's controlling terminal inaccessible to the TUI.
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut child = command.spawn().unwrap();
    read_until(&master, Duration::from_secs(5), b"\x1b[?25h");
    pty::write_all(master.as_raw_fd(), b"\x1b[200~AAAA BBBB\x1b[201~");
    read_until(&master, Duration::from_secs(2), b"AAAA BBBB");
    select(&master, 12, 15);
    let output = read_until(
        &master,
        Duration::from_millis(1500),
        b"Copy failed: clipboard helper timed out",
    );
    assert!(!contains(&output, b"Copied!"), "A reported success");
    assert!(!contains(&output, b"\x1b]52;"), "A wrote OSC52");
    let pid = fixture.read("a.pid");
    let proc = PathBuf::from(format!("/proc/{}", pid.trim().parse::<u32>().unwrap()));
    assert_eq!(fixture.read("clipboard"), "initial");
    if copy_b {
        select(&master, 17, 20);
        let output = read_until(&master, Duration::from_millis(1500), b"Copied!");
        assert!(!contains(&output, b"\x1b]52;"), "B wrote OSC52");
        assert_eq!(fixture.read("clipboard"), "BBBB");
    }
    if stay_open {
        fixture.release();
        let output = pty::read_written(master.as_raw_fd(), Duration::from_millis(350), |_| false);
        assert!(
            !contains(&output, b"\x1b]52;"),
            "A wrote OSC52 after cancellation"
        );
        assert_eq!(fixture.read("clipboard"), "BBBB", "late copy replaced B");
        assert!(
            !proc.exists(),
            "clipboard helper remained during interaction: {proc:?}"
        );
    }
    pty::write_all(master.as_raw_fd(), b"\x03");
    read_until(
        &master,
        Duration::from_secs(2),
        b"Press Ctrl+C again to quit",
    );
    pty::write_all(master.as_raw_fd(), b"\x03");
    let output = read_until(&master, Duration::from_secs(2), b"\x1b[?1049l");
    assert!(
        !contains(&output, b"\x1b]52;"),
        "copy wrote OSC52 during exit"
    );
    let status = tokio::time::timeout(Duration::from_secs(1), child.wait()).await;
    if !stay_open {
        fixture.release();
    }
    let status = match status {
        Ok(status) => status.unwrap(),
        Err(error) => {
            // Reap the UI even when this test finds the old exit regression.
            let _ = tokio::time::timeout(Duration::from_secs(1), child.wait()).await;
            panic!("TUI stayed alive after restoring the screen: {error}");
        }
    };
    assert!(status.success(), "TUI exited with {status}");
    assert!(!proc.exists(), "clipboard helper was not reaped: {proc:?}");
    assert_eq!(
        fixture.read("calls"),
        if copy_b {
            "wl-copy AAAA\nwl-copy BBBB\n"
        } else {
            "wl-copy AAAA\n"
        }
    );
    assert_eq!(fixture.read("writes"), if copy_b { "BBBB\n" } else { "" });
    let requests = requests.lock().unwrap();
    assert!(
        !requests
            .iter()
            .any(|path| matches!(path.as_str(), "/api/session/create" | "/api/session/send")),
        "clipboard gestures must not submit the draft: {requests:?}"
    );
    assert_eq!(
        fixture.read("clipboard"),
        if copy_b { "BBBB" } else { "initial" }
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn timed_out_helper_cannot_overwrite_the_next_copy() {
    check_timeout("late-success", "success", true, true).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn timed_out_helper_cannot_start_a_fallback_after_the_next_copy() {
    check_timeout("late-failure", "failure", true, true).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn timed_out_helper_does_not_delay_exit_after_a_successful_copy() {
    check_timeout("quick-exit", "success", true, false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn timed_out_helper_does_not_delay_exit_on_its_own() {
    check_timeout("single-exit", "success", false, false).await;
}
