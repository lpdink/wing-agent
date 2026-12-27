//! Exercise setup exits in a real terminal with a loopback settings server.
#![cfg(unix)]

use std::fs::File;
use std::io::{self, Read};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::json;
use tokio::io::AsyncWriteExt;
use tokio::net::TcpStream;
use tokio::time::{Instant, timeout_at};

mod common;

use common::e2e::{
    read_request, request_path, send_json, send_json_with_status, start_fake_gateway, wing_command,
};
use common::pty::{openpty_pair, read_written, write_all};

const PATH_A: &str = "/synthetic/A/示例 dir/config.yaml";
const PATH_B: &str = "/reloaded/B/示例 dir/config.yaml";
const FIRST_FRAME: &[u8] = b"setup mode";
const LEAVE_SCREEN: &[u8] = b"\x1b[?1049l";
const EXIT_BUDGET: Duration = Duration::from_secs(2);
const FRAME_BUDGET: Duration = Duration::from_secs(5);
// 裸 Esc 单独分批写入，让终端输入解析器有时间消费它。
const ESC_GAP: Duration = Duration::from_millis(110);

#[derive(Clone, Copy, Debug)]
enum ExitKey {
    Q,
    CtrlC,
    Esc,
}

#[derive(Clone, Copy, Debug)]
enum ExtraGet {
    Ok,
    Unavailable,
    SlowBody,
    NoHeaders,
    TruncatedBody,
}

#[derive(Clone, Copy, Debug)]
enum Reload {
    Ok,
    GetFails,
    SchemaFails,
}

#[derive(Clone, Copy, Debug)]
enum HintOutput {
    StderrPipe,
    Terminal,
}

#[derive(Clone)]
struct Fixture {
    extra_get: ExtraGet,
    reload: Option<Reload>,
    path: &'static str,
    requests: Arc<Mutex<Vec<String>>>,
}

struct Scratch(PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn document() -> String {
    json!({
        "values": {}, "fingerprint": "fixture", "setup_mode": true,
        "config_path": "/get-response-is-not-the-panel-path/config.yaml"
    })
    .to_string()
}

async fn unavailable(stream: &mut TcpStream) -> std::io::Result<()> {
    send_json_with_status(
        stream,
        "503 Service Unavailable",
        r#"{"detail":"fixture unavailable"}"#,
    )
    .await
}

async fn extra_get(
    stream: &mut TcpStream,
    behavior: ExtraGet,
    buffer: &mut Vec<u8>,
) -> std::io::Result<()> {
    match behavior {
        ExtraGet::Ok => send_json(stream, &document()).await,
        ExtraGet::Unavailable => unavailable(stream).await,
        ExtraGet::NoHeaders => {
            let _ = read_request(stream, buffer).await;
            Ok(())
        }
        ExtraGet::SlowBody | ExtraGet::TruncatedBody => {
            let body = document();
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
                body.len(),
                &body[..body.len() - 1],
            );
            stream.write_all(response.as_bytes()).await?;
            if matches!(behavior, ExtraGet::SlowBody) {
                tokio::time::sleep(Duration::from_millis(1200)).await;
                stream.write_all(b"}").await?;
            } else {
                let _ = read_request(stream, buffer).await;
            }
            Ok(())
        }
    }
}

async fn handle_connection(mut stream: TcpStream, fixture: Fixture) {
    let mut buffer = Vec::new();
    while let Some((head, _)) = read_request(&mut stream, &mut buffer).await {
        let path = request_path(&head);
        let count = {
            let mut requests = fixture.requests.lock().unwrap();
            requests.push(path.to_owned());
            requests.iter().filter(|seen| *seen == path).count()
        };
        let response = match path {
            "/api/health" => {
                send_json(
                    &mut stream,
                    r#"{"service":"wing-gateway","status":"ok","version":"test","uptime":1}"#,
                )
                .await
            }
            "/api/settings/status" => {
                send_json(
                    &mut stream,
                    r#"{"valid":false,"setup_mode":true,"problems":[]}"#,
                )
                .await
            }
            "/api/settings/schema"
                if count == 2 && matches!(fixture.reload, Some(Reload::SchemaFails)) =>
            {
                unavailable(&mut stream).await
            }
            "/api/settings/schema" => {
                let path = if count == 1 { fixture.path } else { PATH_B };
                let schema = json!({
                    "version": "test", "groups": [], "config_path": path,
                    "root": {"key":"", "path":"", "title":"Gateway", "doc":"", "kind":"object"}
                });
                send_json(&mut stream, &schema.to_string()).await
            }
            "/api/settings/get" if count == 1 => send_json(&mut stream, &document()).await,
            "/api/settings/get" if count == 2 && fixture.reload.is_some() => {
                if matches!(fixture.reload, Some(Reload::GetFails)) {
                    unavailable(&mut stream).await
                } else {
                    send_json(&mut stream, &document()).await
                }
            }
            "/api/settings/get" => extra_get(&mut stream, fixture.extra_get, &mut buffer).await,
            _ => unavailable(&mut stream).await,
        };
        if response.is_err() {
            return;
        }
    }
}

fn contains(output: &[u8], marker: &[u8]) -> bool {
    output.windows(marker.len()).any(|window| window == marker)
}

fn wait_for_frame(fd: RawFd, marker: &[u8]) -> Result<Vec<u8>, String> {
    let output = read_written(fd, FRAME_BUDGET, |bytes| contains(bytes, marker));
    if !contains(&output, marker) {
        return Err(format!(
            "missing terminal marker {:?} after reading {} bytes",
            String::from_utf8_lossy(marker),
            output.len(),
        ));
    }
    Ok(output)
}

fn drain_terminal(master: OwnedFd, output: &mut Vec<u8>) -> io::Result<()> {
    if unsafe { libc::fcntl(master.as_raw_fd(), libc::F_SETFL, libc::O_NONBLOCK) } < 0 {
        return Err(io::Error::last_os_error());
    }
    match File::from(master).read_to_end(output) {
        Ok(_) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::WouldBlock => Ok(()),
        Err(error) => Err(error),
    }
}

fn pty() -> (OwnedFd, OwnedFd) {
    let (master, slave) = openpty_pair();
    unsafe {
        let (master, slave) = (OwnedFd::from_raw_fd(master), OwnedFd::from_raw_fd(slave));
        for fd in [&master, &slave] {
            assert_eq!(
                libc::fcntl(fd.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC),
                0
            );
        }
        let size = libc::winsize {
            ws_row: 30,
            ws_col: 100,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        assert_eq!(libc::ioctl(slave.as_raw_fd(), libc::TIOCSWINSZ, &size), 0);
        let mut attrs = termios(&slave);
        attrs.c_oflag |= libc::OPOST | libc::ONLCR;
        assert_eq!(libc::tcsetattr(slave.as_raw_fd(), libc::TCSANOW, &attrs), 0);
        (master, slave)
    }
}

fn termios(fd: &OwnedFd) -> libc::termios {
    let mut attrs = std::mem::MaybeUninit::uninit();
    unsafe {
        assert_eq!(libc::tcgetattr(fd.as_raw_fd(), attrs.as_mut_ptr()), 0);
        attrs.assume_init()
    }
}

fn assert_restored(before: &libc::termios, after: &libc::termios) {
    assert_eq!(after.c_iflag, before.c_iflag, "input flags");
    assert_eq!(after.c_oflag, before.c_oflag, "output flags");
    assert_eq!(after.c_cflag, before.c_cflag, "control flags");
    assert_eq!(after.c_lflag, before.c_lflag, "local flags");
    assert_eq!(after.c_cc, before.c_cc, "control characters");
}

async fn check_exit(
    key: ExitKey,
    extra_get: ExtraGet,
    reload: Option<Reload>,
    path: &'static str,
    default_entry: bool,
    hint_output: HintOutput,
) {
    let path_kind = if path.is_empty() { "empty" } else { "loaded" };
    let tag =
        format!("{key:?}-{extra_get:?}-{reload:?}-{path_kind}-{default_entry}-{hint_output:?}");
    let requests = Arc::default();
    let (home, port) = start_fake_gateway(
        "wing-setup-quit",
        &tag,
        Fixture {
            extra_get,
            reload,
            path,
            requests: Arc::clone(&requests),
        },
        handle_connection,
    )
    .await;
    let home = Scratch(home);
    std::fs::create_dir_all(home.0.join("tui")).unwrap();
    std::fs::write(
        home.0.join("tui/config.yaml"),
        "rendering:\n  images: off\n",
    )
    .unwrap();

    let (master, slave) = pty();
    let before = termios(&slave);
    let port = port.to_string();
    let explicit = ["tui", "--host", "127.0.0.1", "--port", &port];
    let args = if default_entry {
        &[][..]
    } else {
        &explicit[..]
    };
    let mut command = wing_command(args, &home.0);
    command
        .env_clear()
        .env("HOME", &home.0)
        .env("WING_HOME", &home.0)
        .env("TERM", "xterm-256color")
        .current_dir(&home.0);
    if matches!(hint_output, HintOutput::Terminal) {
        command.stderr(slave.try_clone().unwrap());
    }
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let child = command
        .stdin(slave.try_clone().unwrap())
        .stdout(slave.try_clone().unwrap())
        .spawn()
        .unwrap();
    drop(command);
    let requests_before_exit = Arc::clone(&requests);
    let pty_result = tokio::task::spawn_blocking(move || {
        let fd = master.as_raw_fd();
        let mut terminal_output = wait_for_frame(fd, FIRST_FRAME)?;
        if let Some(reload) = reload {
            write_all(fd, b"R");
            // 终端增量绘制可能跳过未变的斜线，或分开输出双宽字。
            let marker = match reload {
                Reload::Ok => b"reloaded/B".as_slice(),
                Reload::GetFails | Reload::SchemaFails => "败".as_bytes(),
            };
            terminal_output.extend(wait_for_frame(fd, marker)?);
        }
        let keys = match key {
            ExitKey::Q => b"q".as_slice(),
            ExitKey::CtrlC => b"\x03\x03",
            ExitKey::Esc => {
                for _ in 0..2 {
                    write_all(fd, b"\x1b");
                    let output = read_written(fd, ESC_GAP, |bytes| contains(bytes, LEAVE_SCREEN));
                    if contains(&output, LEAVE_SCREEN) {
                        return Err("Esc closed the wizard early".to_owned());
                    }
                    terminal_output.extend(output);
                }
                b"\x1b"
            }
        };
        let before_exit = requests_before_exit.lock().unwrap().clone();
        let deadline = Instant::now() + EXIT_BUDGET;
        write_all(fd, keys);
        terminal_output.extend(read_written(
            fd,
            deadline.saturating_duration_since(Instant::now()),
            |bytes| contains(bytes, LEAVE_SCREEN),
        ));
        Ok((master, deadline, terminal_output, before_exit))
    })
    .await
    .unwrap_or_else(|error| panic!("{tag}: terminal driver failed: {error}"))
    .unwrap_or_else(|error| panic!("{tag}: {error}; requests: {:?}", requests.lock().unwrap()));
    let (live_master, deadline, mut terminal_output, before_exit) = pty_result;
    let output = timeout_at(deadline, child.wait_with_output())
        .await
        .unwrap_or_else(|_| {
            panic!(
                "{tag}: exit timed out; requests: {:?}",
                requests.lock().unwrap()
            )
        })
        .unwrap();

    assert_eq!(output.status.code(), Some(0), "{tag}: {output:?}");
    assert_restored(&before, &termios(&slave));
    drain_terminal(live_master, &mut terminal_output).unwrap();
    let leave_at = terminal_output
        .windows(LEAVE_SCREEN.len())
        .position(|window| window == LEAVE_SCREEN)
        .unwrap_or_else(|| {
            panic!(
                "{tag}: alternate screen not restored; requests: {:?}",
                requests.lock().unwrap()
            )
        });
    let mut actual_requests = requests.lock().unwrap().clone();
    assert_eq!(actual_requests, before_exit, "{tag}: requests during exit");
    let mut expected_requests = vec![
        "/api/settings/status",
        "/api/settings/schema",
        "/api/settings/get",
    ];
    if reload.is_some() {
        expected_requests.extend(["/api/settings/schema", "/api/settings/get"]);
    }
    if default_entry {
        actual_requests.retain(|request| request != "/api/health");
    }
    actual_requests.sort_unstable();
    expected_requests.sort_unstable();
    assert_eq!(actual_requests, expected_requests, "{tag}");
    let expected_path = if matches!(reload, Some(Reload::Ok)) {
        PATH_B
    } else {
        path
    };
    let mut expected_hint = "已退出。配置仍不可用：wing config doctor 查看详情".to_owned();
    if !expected_path.is_empty() {
        expected_hint.push_str(&format!("，或直接编辑 {expected_path}"));
    }
    match hint_output {
        HintOutput::StderrPipe => {
            assert_eq!(
                String::from_utf8(output.stderr).unwrap(),
                format!("{expected_hint}\n"),
                "{tag}"
            );
            assert!(
                !contains(&terminal_output, b"wing config doctor"),
                "{tag}: hint was also sent to stdout"
            );
        }
        HintOutput::Terminal => {
            // 退出 raw mode 后恢复 ONLCR，终端会把提示行的 LF 转成 CRLF。
            assert!(
                contains(
                    &terminal_output[leave_at + LEAVE_SCREEN.len()..],
                    format!("{expected_hint}\r\n").as_bytes(),
                ),
                "{tag}: expected the hint after restoring the screen and terminal output processing"
            );
        }
    }
}

#[tokio::test]
async fn quitting_never_fetches_the_path_again() {
    for extra_get in [
        ExtraGet::Ok,
        ExtraGet::Unavailable,
        ExtraGet::SlowBody,
        ExtraGet::NoHeaders,
    ] {
        for key in [ExitKey::Q, ExitKey::CtrlC, ExitKey::Esc] {
            check_exit(key, extra_get, None, PATH_A, false, HintOutput::StderrPipe).await;
        }
    }
    check_exit(
        ExitKey::Q,
        ExtraGet::TruncatedBody,
        None,
        PATH_A,
        false,
        HintOutput::StderrPipe,
    )
    .await;
}

#[tokio::test]
async fn quitting_uses_the_last_successfully_loaded_panel_path() {
    for reload in [Reload::Ok, Reload::GetFails, Reload::SchemaFails] {
        check_exit(
            ExitKey::Q,
            ExtraGet::Unavailable,
            Some(reload),
            PATH_A,
            false,
            HintOutput::StderrPipe,
        )
        .await;
    }
}

#[tokio::test]
async fn quitting_with_no_panel_path_only_suggests_doctor() {
    check_exit(
        ExitKey::Q,
        ExtraGet::Unavailable,
        None,
        "",
        false,
        HintOutput::StderrPipe,
    )
    .await;
}

#[tokio::test]
async fn default_wing_entry_quits_without_fetching_the_path_again() {
    check_exit(
        ExitKey::Q,
        ExtraGet::NoHeaders,
        None,
        PATH_A,
        true,
        HintOutput::StderrPipe,
    )
    .await;
}

#[tokio::test]
async fn quitting_prints_the_hint_after_restoring_terminal_output_processing() {
    check_exit(
        ExitKey::Q,
        ExtraGet::Ok,
        None,
        PATH_A,
        false,
        HintOutput::Terminal,
    )
    .await;
}
