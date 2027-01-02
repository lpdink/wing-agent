//! Exercise format validation with the real CLI and isolated loopback endpoints.

use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Output, Stdio};
use std::sync::{Arc, Mutex};

use serde_json::{Value, json};
use tokio::io::AsyncWriteExt;
use tokio::net::TcpStream;
use tokio::sync::Notify;

#[allow(dead_code)]
#[path = "common/e2e.rs"]
mod e2e;

use e2e::{
    RUN_TIMEOUT, ScriptedEvents, read_request, request_path, send_connected, send_json_with_status,
    start_fake_gateway, upgrade_websocket, wait_for_ws_disconnect, wing_command,
};

const CREATED: &str = "fixture-created";
const EXISTING: &str = "sid101";
const INPUT: &str = "  from-stdin  ";
const PROMPT: &str = "  from-argv  ";
const RESULT: &str = "synthetic result";
const INVALID: &[&str] = &[
    "stream-jsonl",
    "json",
    "stream_json",
    "STREAM-JSON",
    "stream-json ",
    "",
];
const RUN: &[&str] = &["run", "-r", EXISTING, "-p", PROMPT, "--no-notify", "--json"];

#[derive(Default)]
struct Gateway {
    requests: Mutex<Vec<(String, Value)>>,
    prompt: Notify,
}

async fn handle(mut stream: TcpStream, gateway: Arc<Gateway>) {
    let mut buffer = Vec::new();
    while let Some((head, body)) = read_request(&mut stream, &mut buffer).await {
        let path = request_path(&head);
        let body = if body.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&body).unwrap()
        };
        gateway.requests.lock().unwrap().push((path.into(), body));
        let payload = match path {
            "/api/health" => {
                json!({"service": "wing-gateway", "status": "ok", "version": "test", "uptime": 1})
            }
            "/api/settings/status" => {
                json!({"valid": true, "setup_mode": false, "problems": [], "fingerprint": "fp"})
            }
            "/api/session/create" => {
                json!({"session_id": CREATED, "template_name": "default", "backend": "memory"})
            }
            "/api/session/resume" => json!({"session_id": EXISTING, "template_name": "default"}),
            "/api/session/info" => json!({
                "model": "synthetic", "api_url": "", "tools": [], "total_tokens": 0,
                "context_window_tokens": 1, "thinking": false, "yolo": false,
                "context_stats": {"message_count": 0, "total_tokens": 0},
            }),
            "/api/session/subscribe" => json!({"ok": true}),
            "/api/session/send" => {
                gateway.prompt.notify_one();
                json!({"ok": true, "request_id": "fake"})
            }
            "/ws" => {
                serve_turn(stream, &head, &gateway).await;
                return;
            }
            _ => {
                let _ = send_json_with_status(&mut stream, "404 Not Found", "{}").await;
                return;
            }
        };
        if send_json_with_status(&mut stream, "200 OK", &payload.to_string())
            .await
            .is_err()
        {
            return;
        }
    }
}

async fn serve_turn(stream: TcpStream, head: &str, gateway: &Gateway) {
    let Ok(mut ws) = upgrade_websocket(stream, head).await else {
        return;
    };
    send_connected(&mut ws, "fake").await.unwrap();
    gateway.prompt.notified().await;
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
    for mut frame in [
        json!({"type": "turn_started"}),
        json!({"type": "assistant_turn", "uuid": "a1", "model": "synthetic", "stop_reason": "end_turn",
            "content_blocks": [{"type": "text", "text": RESULT}]}),
        json!({"type": "turn_result", "uuid": "r1", "subtype": "success", "is_error": false,
            "num_turns": 1, "duration_ms": 1, "result": RESULT}),
        json!({"type": "done"}),
    ] {
        frame["session_id"] = json!(CREATED);
        frame["request_id"] = json!("fake");
        frame["created_at"] = json!("2026-01-01T00:00:00");
        if events.send(frame).await.is_err() {
            return;
        }
    }
    wait_for_ws_disconnect(ws).await;
}

struct Home(PathBuf);

impl Home {
    fn for_port(tag: &str, port: u16) -> Self {
        let home = Self(e2e::scratch_home("wing-input-format", tag));
        std::fs::write(
            home.0.join("core/config.yaml"),
            format!("gateway: {{host: 127.0.0.1, port: {port}}}\n"),
        )
        .unwrap();
        home
    }
}

fn listen_without_accepting(tag: &str) -> (Home, TcpListener) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let home = Home::for_port(tag, listener.local_addr().unwrap().port());
    (home, listener)
}

fn assert_no_connection(listener: &TcpListener) {
    let error = listener
        .accept()
        .expect_err("wing connected to the gateway");
    assert_eq!(error.kind(), std::io::ErrorKind::WouldBlock);
}

impl Drop for Home {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

async fn live_gateway(tag: &str) -> (Home, Arc<Gateway>) {
    let gateway = Arc::new(Gateway::default());
    let (home, _) =
        start_fake_gateway("wing-input-format", tag, Arc::clone(&gateway), handle).await;
    (Home(home), gateway)
}

async fn invoke(home: &Path, args: &[&str]) -> Output {
    let mut command = wing_command(args, home);
    command
        .env_clear()
        .env("HOME", home)
        .env("WING_HOME", home)
        .env("WING_GATEWAY_CMD", home.join("fake-gateway"))
        .current_dir(home)
        .stdin(Stdio::piped());
    if let Some(profile) = std::env::var_os("LLVM_PROFILE_FILE") {
        command.env("LLVM_PROFILE_FILE", profile);
    }
    let mut child = command.spawn().unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let line = json!({"type": "user", "message": {"role": "user", "content": INPUT}});
    let write = stdin.write_all(format!("{line}\n").as_bytes()).await;
    if let Err(error) = write {
        assert_eq!(error.kind(), std::io::ErrorKind::BrokenPipe, "{args:?}");
    }
    drop(stdin);
    tokio::time::timeout(RUN_TIMEOUT, child.wait_with_output())
        .await
        .unwrap_or_else(|_| panic!("wing {args:?} did not exit"))
        .unwrap()
}

fn format_error(value: &str) -> String {
    format!("invalid input format: '{value}' (expected text or stream-json)\n")
}

async fn assert_invalid_matrix(home: &Home) {
    for value in INVALID {
        let equals = format!("--input-format={value}");
        for format_args in [&["--input-format", value][..], &[equals.as_str()][..]] {
            for suffix in [&[][..], &["new", "--json"][..], RUN, &["-p", PROMPT][..]] {
                let args = [format_args, suffix].concat();
                let output = invoke(&home.0, &args).await;
                assert_eq!(output.status.code(), Some(1), "{args:?}: {output:?}");
                assert!(output.stdout.is_empty(), "{args:?}: {output:?}");
                assert_eq!(output.stderr, format_error(value).as_bytes(), "{args:?}");
            }
        }
    }
}

#[tokio::test]
async fn invalid_formats_do_not_reach_a_listening_gateway() {
    let (home, listener) = listen_without_accepting("invalid-live");
    assert_invalid_matrix(&home).await;
    assert_no_connection(&listener);
}

#[cfg(unix)]
#[tokio::test]
async fn invalid_formats_do_not_start_a_gateway() {
    use std::os::unix::fs::PermissionsExt;

    let socket = tokio::net::TcpSocket::new_v4().unwrap();
    socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let home = Home::for_port("invalid-cold", socket.local_addr().unwrap().port());
    let executable = home.0.join("fake-gateway");
    std::fs::write(
        &executable,
        "#!/bin/sh\nprintf 1 >> \"$WING_HOME/started\"\nexit 1\n",
    )
    .unwrap();
    std::fs::set_permissions(executable, std::fs::Permissions::from_mode(0o700)).unwrap();
    assert_invalid_matrix(&home).await;
    assert!(!home.0.join("started").exists());
    drop(socket);
}

#[tokio::test]
async fn invalid_format_preserves_earlier_diagnostics() {
    let (home, listener) = listen_without_accepting("precedence");
    let invalid = format_error("stream-jsonl");
    let cases: &[(&[&str], i32, &str)] = &[
        (
            &[
                "--input-format=stream-jsonl",
                "--output-format",
                "stream-json",
            ],
            1,
            &invalid,
        ),
        (
            &[
                "--input-format=stream-jsonl",
                "--unknown-option=bad",
                "new",
                "--json",
            ],
            1,
            &invalid,
        ),
        (
            &[
                "--input-format",
                "stream-jsonl",
                "--unknown-option=bad",
                "new",
                "--json",
            ],
            2,
            "error: unexpected argument '--unknown-option'",
        ),
        (
            &[
                "--input-format=stream-jsonl",
                "--resume-session-at=3",
                "new",
            ],
            1,
            "wing error: --resume-session-at=3 is not supported",
        ),
        (
            &["--input-format=stream-jsonl", "--tag", "synthetic", "new"],
            1,
            "wing error: top-level --tag only applies to stdio mode",
        ),
        (
            &[
                "--input-format=stream-jsonl",
                "--output-format=invalid",
                "-p",
                PROMPT,
            ],
            1,
            "invalid output format: 'invalid' (expected text, json, or stream-json)\n",
        ),
    ];
    for &(args, code, diagnostic) in cases {
        let output = invoke(&home.0, args).await;
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert_eq!(output.status.code(), Some(code), "{args:?}: {stderr}");
        assert!(output.stdout.is_empty(), "{args:?}");
        assert!(stderr.starts_with(diagnostic), "{args:?}: {stderr}");
        if diagnostic != invalid {
            assert!(
                !stderr.contains("invalid input format"),
                "{args:?}: {stderr}"
            );
        }
    }
    assert_no_connection(&listener);
}

async fn assert_delivery(
    tag: &str,
    args: &[&str],
    expected: &[&str],
    prompt: Option<(&str, &str)>,
) -> String {
    let (home, gateway) = live_gateway(tag).await;
    let output = invoke(&home.0, args).await;
    assert_eq!(output.status.code(), Some(0), "{args:?}: {output:?}");
    let requests = gateway.requests.lock().unwrap();
    let paths: Vec<_> = requests
        .iter()
        .map(|(path, _)| path.as_str())
        .filter(|path| {
            !matches!(
                *path,
                "/api/health" | "/api/settings/status" | "/api/session/info"
            )
        })
        .collect();
    assert_eq!(paths, expected, "{args:?}");
    for (path, body) in requests.iter() {
        match path.as_str() {
            "/api/session/resume" => assert_eq!(body["session_id"], EXISTING, "{args:?}"),
            "/api/session/subscribe" => assert_eq!(body["session_id"], CREATED, "{args:?}"),
            "/api/session/send" => {
                let (session, content) = prompt.expect("expected prompt for send request");
                assert_eq!(body["session_id"], session, "{args:?}");
                assert_eq!(body["content"], content, "{args:?}");
            }
            _ => {}
        }
    }
    String::from_utf8(output.stdout).unwrap()
}

const STDIO_PATHS: &[&str] = &[
    "/ws",
    "/api/session/create",
    "/api/session/subscribe",
    "/api/session/send",
];

#[tokio::test]
async fn default_and_explicit_text_keep_their_dispatch_targets() {
    for format in [&[][..], &["--input-format", "text"][..]] {
        let stdout = assert_delivery(
            "new",
            &[format, &["new", "--json"]].concat(),
            &["/api/session/create"],
            None,
        )
        .await;
        assert_eq!(
            serde_json::from_str::<Value>(&stdout).unwrap()["session_id"],
            CREATED
        );
        let stdout = assert_delivery(
            "run",
            &[format, RUN].concat(),
            &["/api/session/resume", "/api/session/send"],
            Some((EXISTING, PROMPT)),
        )
        .await;
        assert_eq!(
            serde_json::from_str::<Value>(&stdout).unwrap()["session_id"],
            EXISTING
        );
        let stdout = assert_delivery(
            "prompt",
            &[format, &["-p", PROMPT]].concat(),
            STDIO_PATHS,
            Some((CREATED, PROMPT)),
        )
        .await;
        assert_eq!(stdout.trim(), RESULT);
    }
}

#[tokio::test]
async fn stream_json_reads_and_delivers_the_stdin_prompt() {
    for format in [
        &["--input-format=stream-json", "--unknown-option=bad"][..],
        &["--input-format", "stream-json"][..],
    ] {
        for output in ["text", "stream-json"] {
            let args = [format, &["--output-format", output]].concat();
            let stdout =
                assert_delivery("stream", &args, STDIO_PATHS, Some((CREATED, INPUT))).await;
            if output == "text" {
                assert_eq!(stdout.trim(), RESULT);
            } else {
                let frames: Vec<Value> = stdout
                    .lines()
                    .map(|line| serde_json::from_str(line).unwrap())
                    .collect();
                let results: Vec<_> = frames
                    .iter()
                    .filter(|frame| frame["type"] == "result")
                    .collect();
                assert_eq!(results.len(), 1, "{stdout}");
                assert_eq!(results[0]["result"], RESULT);
                assert_eq!(results[0]["is_error"], false);
            }
        }
    }
}
