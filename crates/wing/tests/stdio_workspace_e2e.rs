//! Run the real stdio entry points with synthetic working directories and a loopback gateway.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Output, Stdio};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::AsyncWriteExt;
use tokio::net::TcpStream;
use tokio::process::Command;
use tokio::sync::Notify;

#[allow(dead_code)]
#[path = "common/e2e.rs"]
mod e2e;

use e2e::{
    ScriptedEvents, is_websocket_upgrade, read_request, request_path, scratch_home, send_connected,
    send_json, start_fake_gateway, upgrade_websocket, wait_for_ws_disconnect, wing_command,
};

const PREFIX: &str = "wing-stdio-workspace";
const TIMEOUT: Duration = Duration::from_secs(8);
const PROMPT: &str = "workspace probe";
const RESULT: &str = "fixture-ok";
const AUTO: &str = "fixture-auto";
const NAMED: &str = "fixture-named";
const EXISTING: &str = "fixture-existing";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mode {
    Text,
    Json,
    StreamJson,
    Resident,
}

impl Mode {
    const ALL: [Self; 4] = [Self::Text, Self::Json, Self::StreamJson, Self::Resident];

    fn args(self) -> &'static [&'static str] {
        match self {
            Self::Text => &["-p", PROMPT, "--output-format", "text"],
            Self::Json => &["-p", PROMPT, "--output-format", "json"],
            Self::StreamJson => &["-p", PROMPT, "--output-format", "stream-json"],
            Self::Resident => &[
                "--input-format",
                "stream-json",
                "--output-format",
                "stream-json",
            ],
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Target {
    Auto,
    Named,
    Adopt,
    Resume,
}

impl Target {
    const ALL: [Self; 4] = [Self::Auto, Self::Named, Self::Adopt, Self::Resume];

    fn args(self) -> &'static [&'static str] {
        match self {
            Self::Auto => &[],
            Self::Named => &["--session-id", NAMED],
            Self::Adopt => &["--session-id", EXISTING],
            Self::Resume => &["-r", EXISTING],
        }
    }

    fn id(self) -> &'static str {
        match self {
            Self::Auto => AUTO,
            Self::Named => NAMED,
            Self::Adopt | Self::Resume => EXISTING,
        }
    }
}

struct Scratch(PathBuf);

impl Scratch {
    fn new(tag: &str) -> Self {
        Self(scratch_home(PREFIX, tag).canonicalize().unwrap())
    }

    fn directory(&self, name: impl AsRef<Path>) -> PathBuf {
        let path = self.0.join(name);
        fs::create_dir(&path).unwrap();
        path
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct Gateway {
    returned_id: &'static str,
    saved_workspace: PathBuf,
    requests: Mutex<Vec<(String, Value)>>,
    sent: Notify,
}

async fn handle_connection(mut stream: TcpStream, gateway: Arc<Gateway>) {
    let mut buf = Vec::new();
    while let Some((head, body)) = read_request(&mut stream, &mut buf).await {
        let path = request_path(&head);
        let body = if body.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&body).unwrap()
        };
        gateway
            .requests
            .lock()
            .unwrap()
            .push((path.into(), body.clone()));
        let reply = match path {
            "/ws" if is_websocket_upgrade(&head) => {
                let mut ws = upgrade_websocket(stream, &head).await.unwrap();
                send_connected(&mut ws, "workspace-fixture").await.unwrap();
                tokio::select! {
                    () = gateway.sent.notified() => {}
                    _ = wait_for_ws_close(&mut ws) => return,
                }
                let subscription = gateway
                    .requests
                    .lock()
                    .unwrap()
                    .iter()
                    .find(|(path, _)| path == "/api/session/subscribe")
                    .map(|(_, body)| body.clone());
                let mut events = ScriptedEvents {
                    ws: &mut ws,
                    subscription: subscription.as_ref(),
                };
                let result = json!({
                    "type": "turn_result", "uuid": "fixture-result", "subtype": "success",
                    "is_error": false, "result": RESULT, "num_turns": 1, "duration_ms": 1,
                    "session_id": gateway.returned_id, "request_id": "fixture-turn",
                    "created_at": "2026-01-01T00:00:00Z",
                });
                let done = json!({
                    "type": "done", "session_id": gateway.returned_id, "request_id": "fixture-turn",
                    "created_at": "2026-01-01T00:00:00Z",
                });
                if events.send(result).await.is_ok() && events.send(done).await.is_ok() {
                    wait_for_ws_disconnect(ws).await;
                }
                return;
            }
            "/api/health" => {
                json!({"service":"wing-gateway", "status":"ok", "version":"fixture", "uptime":1})
            }
            "/api/settings/status" => {
                json!({"valid":true, "setup_mode":false, "problems":[], "fingerprint":"fixture"})
            }
            "/api/session/create" | "/api/session/resume" => json!({
                "session_id": gateway.returned_id, "template_name": "default", "backend": "memory",
                "workspace": if body["session_id"] == EXISTING { json!(gateway.saved_workspace) } else { body["workspace"].clone() },
            }),
            "/api/session/subscribe" | "/api/session/send" => {
                json!({"ok":true, "request_id":"fixture-turn"})
            }
            _ => panic!("unexpected gateway request: {path} {body}"),
        };
        if send_json(&mut stream, &reply.to_string()).await.is_err() {
            return;
        }
        if path == "/api/session/send" {
            gateway.sent.notify_one();
        }
    }
}

async fn wait_for_ws_close(ws: &mut tokio_tungstenite::WebSocketStream<TcpStream>) {
    use futures_util::StreamExt;
    while let Some(Ok(frame)) = ws.next().await {
        if frame.is_close() {
            break;
        }
    }
}

fn command(args: &[&str], home: &Scratch, cwd: &Path, deleted: bool) -> Command {
    assert!(
        home.0.is_absolute(),
        "fixture HOME must survive the cwd change"
    );
    let mut cmd = wing_command(args, &home.0);
    cmd.env_clear()
        .env("HOME", &home.0)
        .env("USERPROFILE", &home.0)
        .env("WING_HOME", &home.0)
        .env("WING_GATEWAY_CMD", home.0.join("fake-gateway"))
        .current_dir(cwd);
    if let Some(profile) = std::env::var_os("LLVM_PROFILE_FILE") {
        cmd.env("LLVM_PROFILE_FILE", std::path::absolute(profile).unwrap());
    }
    #[cfg(target_os = "linux")]
    if deleted {
        use std::ffi::CString;
        let path = CString::new(cwd.as_os_str().as_encoded_bytes()).unwrap();
        // SAFETY: rmdir is async-signal-safe and path is an owned, NUL-terminated string.
        unsafe {
            cmd.pre_exec(move || {
                if libc::rmdir(path.as_ptr()) == 0 {
                    Ok(())
                } else {
                    Err(std::io::Error::last_os_error())
                }
            });
        }
    }
    #[cfg(not(target_os = "linux"))]
    assert!(!deleted);
    cmd
}

async fn run(mut cmd: Command, mode: Mode, leave_stdin_open: bool) -> Output {
    if mode == Mode::Resident {
        cmd.stdin(Stdio::piped());
    }
    let mut child = cmd.spawn().unwrap();
    tokio::time::timeout(TIMEOUT, async {
        let mut stdin = child.stdin.take();
        if !leave_stdin_open && let Some(mut stdin) = stdin.take() {
            let frame = json!({"type":"user", "message":{"role":"user", "content":PROMPT}});
            if let Err(error) = stdin.write_all(format!("{frame}\n").as_bytes()).await {
                assert_eq!(error.kind(), std::io::ErrorKind::BrokenPipe);
            }
        }
        let output = child.wait_with_output().await.unwrap();
        drop(stdin);
        output
    })
    .await
    .unwrap_or_else(|_| panic!("wing did not exit: {cmd:?}"))
}

async fn start_gateway(tag: &str, root: &Scratch, id: &'static str) -> (Scratch, Arc<Gateway>) {
    let gateway = Arc::new(Gateway {
        returned_id: id,
        saved_workspace: root.0.join("saved"),
        requests: Mutex::default(),
        sent: Notify::new(),
    });
    let (home, _) = start_fake_gateway(PREFIX, tag, Arc::clone(&gateway), handle_connection).await;
    (Scratch(home.canonicalize().unwrap()), gateway)
}

async fn assert_forwarded(
    root: &Scratch,
    tag: &str,
    cwd: &Path,
    deleted: bool,
    mode: Mode,
    target: Target,
) {
    let (home, gateway) = start_gateway(tag, root, target.id()).await;
    let mut cmd = command(mode.args(), &home, cwd, deleted);
    cmd.args(target.args());
    let output = run(cmd, mode, false).await;
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(output.status.success(), "{tag}: {stderr}");
    assert_eq!(
        stderr.trim_end(),
        format!("session_id: {}", target.id()),
        "{tag}"
    );
    let stdout = String::from_utf8(output.stdout).unwrap();
    if mode == Mode::Text {
        assert_eq!(stdout.trim_end(), RESULT, "{tag}");
    } else {
        let frames: Vec<Value> = stdout
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        if mode == Mode::Json {
            assert_eq!(frames.len(), 1, "{tag}: {frames:?}");
        } else {
            assert_eq!(
                frames
                    .iter()
                    .filter(|frame| frame["type"] == "result")
                    .count(),
                1,
                "{tag}: {frames:?}"
            );
        }
        let result = frames.last().unwrap();
        assert_eq!(result["type"], "result", "{tag}");
        assert_eq!(result["session_id"], target.id(), "{tag}");
        assert_eq!(result["is_error"], false, "{tag}");
        assert_eq!(result["result"], RESULT, "{tag}");
    }

    let requests = gateway.requests.lock().unwrap();
    let session_path = if target == Target::Resume {
        "/api/session/resume"
    } else {
        "/api/session/create"
    };
    let paths: Vec<_> = requests.iter().map(|(path, _)| path.as_str()).collect();
    assert_eq!(
        paths,
        [
            "/api/health",
            "/api/settings/status",
            "/ws",
            session_path,
            "/api/session/subscribe",
            "/api/session/send"
        ],
        "{tag}"
    );
    let session = &requests[3].1;
    if target == Target::Auto {
        assert!(session.get("session_id").is_none(), "{tag}: {session}");
    } else {
        assert_eq!(session["session_id"], target.id(), "{tag}");
    }
    if target == Target::Resume {
        assert!(session.get("workspace").is_none(), "{tag}: {session}");
    } else {
        let workspace = Path::new(session["workspace"].as_str().unwrap());
        assert_eq!(
            workspace.canonicalize().unwrap(),
            cwd.canonicalize().unwrap(),
            "{tag}"
        );
        // Windows may change the spelling of the temp root (for example, its verbatim prefix).
        if cfg!(windows) {
            assert_eq!(workspace.file_name(), cwd.file_name(), "{tag}");
        } else {
            assert_eq!(workspace.as_os_str(), cwd.as_os_str(), "{tag}");
        }
    }
    assert_eq!(requests[4].1["session_id"], target.id(), "{tag}");
    assert_eq!(requests[4].1["replay"], false, "{tag}");
    assert_eq!(
        requests[5].1,
        json!({"session_id": target.id(), "content": PROMPT}),
        "{tag}"
    );
}

#[tokio::test]
async fn valid_workspaces_are_forwarded_verbatim() {
    let root = Scratch::new("valid");
    root.directory("saved");
    // Windows disallows trailing spaces in ordinary directory names.
    let spaced = if cfg!(windows) {
        " 例 程"
    } else {
        " 例 程 "
    };
    for name in ["job-�", spaced] {
        let cwd = root.directory(name);
        for mode in Mode::ALL {
            for target in Target::ALL {
                let tag = format!("valid-{name}-{mode:?}-{target:?}");
                assert_forwarded(&root, &tag, &cwd, false, mode, target).await;
            }
        }
    }
}

#[tokio::test]
async fn a_different_returned_id_stops_before_subscribe_and_send() {
    let root = Scratch::new("mismatch");
    let (home, gateway) = start_gateway("mismatch-gateway", &root, "different-id").await;
    let mut cmd = command(Mode::Json.args(), &home, &root.0, false);
    cmd.args(Target::Named.args());
    let output = run(cmd, Mode::Json, false).await;
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert_eq!(output.status.code(), Some(1), "{stderr}");
    assert!(
        stderr.contains("asked for fixture-named, got different-id"),
        "{stderr}"
    );
    assert!(output.stdout.is_empty());
    let requests = gateway.requests.lock().unwrap();
    let paths: Vec<_> = requests.iter().map(|(path, _)| path.as_str()).collect();
    assert_eq!(
        paths,
        [
            "/api/health",
            "/api/settings/status",
            "/ws",
            "/api/session/create"
        ]
    );
}

#[cfg(target_os = "linux")]
mod linux {
    use super::*;
    use std::ffi::OsStr;
    use std::io::ErrorKind;
    use std::net::TcpListener;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::PermissionsExt;
    use tokio::net::TcpSocket;

    const INVALID: [(&str, &[u8], bool); 3] = [
        ("ff", b"job-\xff", false),
        ("fe", b"job-\xfe", false),
        ("deleted", b"deleted", true),
    ];

    fn point_at(home: &Scratch, port: u16) {
        fs::write(
            home.0.join("core/config.yaml"),
            format!("gateway:\n  host: 127.0.0.1\n  port: {port}\n"),
        )
        .unwrap();
    }

    fn listen(home: &Scratch) -> TcpListener {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        point_at(home, listener.local_addr().unwrap().port());
        listener
    }

    fn assert_no_connections(listener: &TcpListener) {
        let err = listener
            .accept()
            .expect_err("wing connected to the gateway");
        assert_eq!(err.kind(), ErrorKind::WouldBlock);
    }

    fn assert_workspace_error(output: Output, deleted: bool, target: Target, case: &str) {
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert_eq!(output.status.code(), Some(1), "{case}: {stderr}");
        assert!(output.stdout.is_empty(), "{case}: {:?}", output.stdout);
        assert_eq!(stderr.lines().count(), 1, "{case}: {stderr}");
        assert!(
            stderr.starts_with("wing error: Cannot determine current working directory:"),
            "{case}: {stderr}"
        );
        let reason = if deleted {
            std::io::Error::from_raw_os_error(libc::ENOENT).to_string()
        } else {
            "path is not valid UTF-8".into()
        };
        assert!(stderr.contains(&reason), "{case}: {stderr}");
        assert!(
            stderr.contains("No gateway was contacted."),
            "{case}: {stderr}"
        );
        assert!(
            stderr.contains("Switch to a readable directory with a valid UTF-8 path."),
            "{case}: {stderr}"
        );
        let has_id = target != Target::Auto;
        assert_eq!(
            stderr.contains("--session-id may create a session"),
            has_id,
            "{case}: {stderr}"
        );
        assert_eq!(stderr.contains("use -r"), has_id, "{case}: {stderr}");
        assert!(
            !stderr.contains("session_id:") && !stderr.contains(PROMPT),
            "{case}: {stderr}"
        );
    }

    #[tokio::test]
    async fn invalid_workspaces_block_create_or_adopt_and_allow_explicit_resume() {
        let root = Scratch::new("invalid");
        root.directory("job-�");
        root.directory("saved");
        for (kind, bytes, deleted) in INVALID {
            let cwd = root.0.join(OsStr::from_bytes(bytes));
            if !deleted {
                fs::create_dir(&cwd).unwrap();
            }
            for mode in Mode::ALL {
                for target in Target::ALL {
                    if deleted {
                        fs::create_dir(&cwd).unwrap();
                    }
                    let tag = format!("invalid-{kind}-{mode:?}-{target:?}");
                    if target == Target::Resume {
                        assert_forwarded(&root, &tag, &cwd, deleted, mode, target).await;
                    } else {
                        let home = Scratch::new(&tag);
                        let listener = listen(&home);
                        let mut cmd = command(mode.args(), &home, &cwd, deleted);
                        cmd.args(target.args());
                        let output = run(cmd, mode, false).await;
                        assert_no_connections(&listener);
                        assert_workspace_error(output, deleted, target, &tag);
                    }
                }
            }
        }
    }

    #[tokio::test]
    async fn invalid_workspaces_stop_before_tagging_or_autostart_without_a_first_frame() {
        for (kind, bytes, deleted) in INVALID {
            for cold in [false, true] {
                let tag = format!("first-frame-{kind}-{cold}");
                let home = Scratch::new(&tag);
                let cwd = home.directory(OsStr::from_bytes(bytes));
                let executable = home.0.join("fake-gateway");
                let marker = home.0.join("gateway-started");
                fs::write(
                    &executable,
                    "#!/bin/sh\n: > \"$WING_HOME/gateway-started\"\n",
                )
                .unwrap();
                fs::set_permissions(&executable, fs::Permissions::from_mode(0o700)).unwrap();
                let mut cmd = command(Mode::Resident.args(), &home, &cwd, deleted);
                cmd.args(Target::Named.args()).args(["--tag", "fixture"]);
                let output = if cold {
                    // Reserve a refused port without freeing it for another test to listen on.
                    let socket = TcpSocket::new_v4().unwrap();
                    socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
                    point_at(&home, socket.local_addr().unwrap().port());
                    run(cmd, Mode::Resident, true).await
                } else {
                    let listener = listen(&home);
                    let output = run(cmd, Mode::Resident, true).await;
                    assert_no_connections(&listener);
                    output
                };
                assert!(!marker.exists(), "{tag}: autostart ran");
                assert_workspace_error(output, deleted, Target::Named, &tag);
            }
        }
    }

    #[tokio::test]
    async fn existing_argument_diagnostics_and_help_precede_workspace_validation() {
        let home = Scratch::new("argument-priority");
        let cwd = home.directory(OsStr::from_bytes(b"job-\xff"));
        let listener = listen(&home);
        for (flags, code, diagnostic) in [
            (
                &["-p", PROMPT, "-r", EXISTING, "--session-id", NAMED][..],
                1,
                "mutually exclusive",
            ),
            (
                &["-p", PROMPT, "--resume-session-at", "fixture-uuid"][..],
                1,
                "--resume-session-at=fixture-uuid is not supported",
            ),
        ] {
            let output = run(command(flags, &home, &cwd, false), Mode::Text, false).await;
            let stderr = String::from_utf8(output.stderr).unwrap();
            assert_eq!(output.status.code(), Some(code), "{stderr}");
            assert!(stderr.contains(diagnostic), "{stderr}");
            assert!(!stderr.contains("current working directory"), "{stderr}");
            assert!(output.stdout.is_empty());
        }
        let mut cmd = command(Mode::Text.args(), &home, &cwd, false);
        cmd.arg(OsStr::from_bytes(b"--tag=\xff"));
        let output = run(cmd, Mode::Text, false).await;
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert_eq!(output.status.code(), Some(2), "{stderr}");
        assert!(
            stderr.contains("argument #5 is not valid UTF-8"),
            "{stderr}"
        );
        assert!(!stderr.contains("current working directory"), "{stderr}");
        assert!(output.stdout.is_empty());
        for (flag, expected) in [("--help", "Usage: wing"), ("--version", "wing ")] {
            let output = run(command(&[flag], &home, &cwd, false), Mode::Text, false).await;
            assert!(output.status.success(), "{flag}: {:?}", output.stderr);
            assert!(output.stderr.is_empty(), "{flag}: {:?}", output.stderr);
            assert!(
                String::from_utf8(output.stdout).unwrap().contains(expected),
                "{flag}"
            );
        }
        assert_no_connections(&listener);
    }
}
