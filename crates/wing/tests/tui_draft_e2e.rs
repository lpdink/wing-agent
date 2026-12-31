//! Real interactive binary against a fake gateway, from handshake to terminal teardown.

use std::sync::{Arc, Mutex};

use tokio::io::AsyncWriteExt;
use tokio::net::TcpStream;

mod common;

use common::e2e::{
    read_request, request_path, run_wing, send_connected, send_json, start_fake_gateway,
    upgrade_websocket, wait_for_ws_disconnect,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Scenario {
    RejectResolve,
    StallPreflight,
    Connected,
    StallReconnect,
    Setup,
}

#[derive(Clone)]
struct DraftGateway {
    requests: Arc<Mutex<Vec<String>>>,
    scenario: Scenario,
}

impl DraftGateway {
    fn reconnecting(&self) -> bool {
        self.requests
            .lock()
            .unwrap()
            .iter()
            .filter(|p| *p == "/ws")
            .count()
            > 1
    }
}

async fn handle_connection(mut stream: TcpStream, gateway: DraftGateway) {
    let mut buffer = Vec::new();
    while let Some((head, body)) = read_request(&mut stream, &mut buffer).await {
        let path = request_path(&head);
        gateway.requests.lock().unwrap().push(path.to_owned());
        let response = match path {
            "/ws" => {
                let mut ws = upgrade_websocket(stream, &head).await.unwrap();
                if gateway.scenario == Scenario::StallReconnect {
                    if !gateway.reconnecting() {
                        // Drop the initial socket, then withhold the next connected frame.
                        send_connected(&mut ws, "tui-draft-test").await.unwrap();
                        return;
                    }
                } else {
                    send_connected(&mut ws, "tui-draft-test").await.unwrap();
                }
                wait_for_ws_disconnect(ws).await;
                return;
            }
            "/api/health" => {
                r#"{"service":"wing-gateway","status":"ok","version":"test","uptime":1}"#
            }
            "/api/settings/status" if gateway.scenario == Scenario::StallPreflight => {
                // Hold the response until the client closes the connection.
                let _ = read_request(&mut stream, &mut buffer).await;
                return;
            }
            "/api/settings/status" if gateway.scenario == Scenario::Setup => {
                r#"{"valid":false,"setup_mode":true,"problems":[]}"#
            }
            "/api/settings/schema" => {
                r#"{"version":"test","root":{"key":"","path":"","title":"Gateway","doc":"","kind":"object"},"config_path":"fixture","groups":[]}"#
            }
            "/api/settings/get" => {
                r#"{"values":{},"fingerprint":"fixture","initial_template":false,"config_path":"fixture","setup_mode":true}"#
            }
            "/api/commands" => r#"{"commands":[]}"#,
            "/api/settings/status" => {
                r#"{"valid":true,"setup_mode":false,"fingerprint":"fixture","problems":[]}"#
            }
            "/api/agent/resolve" if gateway.scenario != Scenario::RejectResolve => {
                include_str!("../../wing-api-client/tests/fixtures/resolved_agent_v2.json")
            }
            "/api/agent/resolve" => {
                assert!(head.starts_with("POST "));
                assert_eq!(
                    serde_json::from_slice::<serde_json::Value>(&body).unwrap(),
                    serde_json::json!({"workspace": std::env::current_dir().unwrap()})
                );
                // A resolve error ends interactive startup before it touches the tty.
                let error = r#"{"error":"bad_request","detail":"fixture resolve rejected"}"#;
                let response = format!(
                    "HTTP/1.1 400 Bad Request\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{error}",
                    error.len()
                );
                stream.write_all(response.as_bytes()).await.unwrap();
                return;
            }
            _ => panic!("unexpected request: {path}"),
        };
        if send_json(&mut stream, response).await.is_err() {
            return;
        }
    }
}

#[tokio::test]
async fn interactive_tui_resolves_after_connecting_and_before_any_session_request() {
    let requests = Arc::default();
    let (home, _) = start_fake_gateway(
        "wing-tui-draft",
        "startup",
        DraftGateway {
            requests: Arc::clone(&requests),
            scenario: Scenario::RejectResolve,
        },
        handle_connection,
    )
    .await;
    let (code, stdout, stderr) = run_wing(&[], &home).await;
    std::fs::remove_dir_all(home).unwrap();

    assert_eq!(code, 1, "{stderr}");
    assert!(stdout.is_empty(), "{stdout:?}");
    assert!(stderr.contains("resolve agent configuration"), "{stderr}");
    assert!(stderr.contains("fixture resolve rejected"), "{stderr}");
    let requests = requests.lock().unwrap();
    let ws = requests.iter().position(|path| path == "/ws").unwrap();
    assert_eq!(requests[ws + 1..], ["/api/agent/resolve"]);
    assert!(
        !requests
            .iter()
            .any(|path| path.starts_with("/api/session/")),
        "{requests:?}"
    );
}

#[cfg(unix)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Exit {
    Hangup,
    InputHangup,
    Quit,
}

#[cfg(unix)]
#[tokio::test]
async fn closing_the_pty_exits_the_tui_even_without_sighup() {
    check_pty_exit(Scenario::StallPreflight, Exit::Hangup).await;
    check_pty_exit(Scenario::Connected, Exit::Hangup).await;
    check_pty_exit(Scenario::StallReconnect, Exit::Hangup).await;
    check_pty_exit(Scenario::StallReconnect, Exit::InputHangup).await;
    check_pty_exit(Scenario::Setup, Exit::Hangup).await;
}

#[cfg(unix)]
#[tokio::test]
async fn quitting_with_a_live_pty_restores_the_screen_and_succeeds() {
    check_pty_exit(Scenario::Setup, Exit::Quit).await;
    check_pty_exit(Scenario::Connected, Exit::Quit).await;
}

#[cfg(unix)]
async fn check_pty_exit(scenario: Scenario, exit: Exit) {
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::time::Duration;

    use common::e2e::wing_command;
    use common::pty::{openpty_pair, read_written};

    let gateway = DraftGateway {
        requests: Arc::default(),
        scenario,
    };
    let requests = gateway.requests.clone();
    let (home, _) = start_fake_gateway(
        "wing-tui-draft",
        &format!("{scenario:?}-{exit:?}"),
        gateway.clone(),
        handle_connection,
    )
    .await;
    if exit == Exit::Quit {
        // The test terminal does not respond to image queries. Keep its first keystroke for the TUI.
        std::fs::create_dir_all(home.join("tui")).unwrap();
        std::fs::write(home.join("tui/config.yaml"), "rendering:\n  images: off\n").unwrap();
    }
    fn pair() -> (OwnedFd, OwnedFd) {
        let (master, slave) = openpty_pair();
        // Keep the only master in the parent so dropping it really hangs up the slave.
        unsafe {
            assert_eq!(libc::fcntl(master, libc::F_SETFD, libc::FD_CLOEXEC), 0);
            let size = libc::winsize {
                ws_row: 30,
                ws_col: 100,
                ws_xpixel: 0,
                ws_ypixel: 0,
            };
            assert_eq!(libc::ioctl(slave, libc::TIOCSWINSZ, &size), 0);
            (OwnedFd::from_raw_fd(master), OwnedFd::from_raw_fd(slave))
        }
    }
    let (master, slave) = pair();
    let (input_master, stdin) = if exit == Exit::InputHangup {
        let (master, slave) = pair();
        (Some(master), slave)
    } else {
        (None, slave.try_clone().unwrap())
    };
    let mut command = wing_command(&["tui"], &home);
    for key in ["SSH_CONNECTION", "SSH_CLIENT", "SSH_TTY", "MOSH_CONNECTION"] {
        command.env_remove(key);
    }
    if scenario != Scenario::Connected {
        command.env("SSH_TTY", "fixture");
    }
    // No controlling terminal: neither SIGHUP nor a fallback to the test runner's /dev/tty.
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let capture_error = matches!(
        scenario,
        Scenario::StallReconnect | Scenario::StallPreflight
    );
    if !capture_error && exit != Exit::Quit {
        command.stderr(slave.try_clone().unwrap());
    }
    let child = command.stdin(stdin).stdout(slave).spawn().unwrap();
    let _live_output = tokio::task::spawn_blocking(move || {
        if scenario == Scenario::StallPreflight {
            let deadline = std::time::Instant::now() + Duration::from_secs(10);
            while gateway.requests.lock().unwrap().is_empty() {
                assert!(std::time::Instant::now() < deadline, "no preflight request");
                std::thread::sleep(Duration::from_millis(10));
            }
            return None;
        }
        let marker = if scenario == Scenario::Setup {
            b"setup mode".as_slice()
        } else {
            b"\x1b[?25h"
        };
        let ready = |bytes: &[u8]| bytes.windows(marker.len()).any(|w| w == marker);
        let output = read_written(master.as_raw_fd(), Duration::from_secs(10), ready);
        assert!(
            ready(&output),
            "no first frame: {}",
            String::from_utf8_lossy(&output)
        );
        if exit == Exit::Quit {
            let keys = if scenario == Scenario::Setup {
                b"q".as_slice()
            } else {
                b"\x03\x03"
            };
            common::pty::write_all(master.as_raw_fd(), keys);
            let left = |bytes: &[u8]| bytes.windows(8).any(|w| w == b"\x1b[?1049l");
            let output = read_written(master.as_raw_fd(), Duration::from_secs(5), left);
            assert!(
                left(&output),
                "{scenario:?} did not leave the alternate screen"
            );
            return Some(master);
        }
        if scenario == Scenario::Setup {
            // Prove the wizard has reached its input loop before hanging up.
            common::pty::write_all(master.as_raw_fd(), b"\x03");
            let warned = |bytes: &[u8]| bytes.windows(6).any(|w| w == b"Ctrl+C");
            let output = read_written(master.as_raw_fd(), Duration::from_secs(5), warned);
            assert!(warned(&output), "setup never handled Ctrl+C");
        }
        if scenario == Scenario::StallReconnect {
            // Keep draining the PTY so rendering the reconnect toast cannot block on a full buffer.
            let deadline = std::time::Instant::now() + Duration::from_secs(10);
            while !gateway.reconnecting() {
                assert!(
                    std::time::Instant::now() < deadline,
                    "gateway reconnect never started"
                );
                read_written(master.as_raw_fd(), Duration::from_millis(50), |_| false);
            }
        }
        drop(input_master);
        (exit == Exit::InputHangup).then_some(master)
    })
    .await
    .unwrap();
    let output = tokio::time::timeout(Duration::from_secs(4), child.wait_with_output())
        .await
        .expect("TUI did not exit")
        .unwrap();
    let expected = if exit == Exit::Quit { 0 } else { 1 };
    assert_eq!(
        output.status.code(),
        Some(expected),
        "{scenario:?} {exit:?}, {output:?}"
    );
    if exit == Exit::Quit && scenario == Scenario::Setup {
        assert!(
            String::from_utf8_lossy(&output.stderr).contains("wing config doctor"),
            "{output:?}"
        );
    }
    if capture_error {
        assert!(
            String::from_utf8_lossy(&output.stderr).contains("terminal disconnected"),
            "{output:?}"
        );
    }
    let requests = requests.lock().unwrap();
    assert!(
        requests.iter().all(|p| matches!(
            p.as_str(),
            "/api/settings/status"
                | "/api/settings/schema"
                | "/api/settings/get"
                | "/ws"
                | "/api/agent/resolve"
                | "/api/commands"
        )),
        "{requests:?}"
    );
    if scenario == Scenario::Setup || scenario == Scenario::StallPreflight {
        assert!(!requests.iter().any(|p| p == "/ws"));
        std::fs::remove_dir_all(home).unwrap();
        return;
    }
    let draw_errors: usize = std::fs::read_dir(home.join("tui/logs"))
        .unwrap()
        .map(|entry| {
            std::fs::read_to_string(entry.unwrap().path())
                .unwrap()
                .matches("draw error:")
                .count()
        })
        .sum();
    if exit == Exit::Quit {
        assert_eq!(draw_errors, 0);
    } else {
        assert!(draw_errors <= 1, "{scenario:?}, {draw_errors} draw errors");
    }
    std::fs::remove_dir_all(home).unwrap();
}
