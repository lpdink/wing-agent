//! Exercise CLI resume routing against an isolated HTTP/WS gateway.

use std::path::PathBuf;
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
    RUN_TIMEOUT, ScriptedEvents, is_websocket_upgrade, read_request, request_path, send_connected,
    send_json_with_status, start_fake_gateway, upgrade_websocket, wait_for_ws_disconnect,
    wing_command,
};

const OLD: &str = "old-A";
const OTHER: &str = "old-B";
const NEW: &str = "new-C";
const PARENT: &str = "parent-P";
const PROMPT: &str = "continue-A";
const RESULT: &str = "synthetic turn complete";

#[derive(Debug)]
struct Request {
    path: String,
    body: Value,
}

#[derive(Default)]
struct Gateway {
    requests: Mutex<Vec<Request>>,
    sent: Notify,
}

async fn handle_connection(mut stream: TcpStream, gateway: Arc<Gateway>) {
    let mut buffer = Vec::new();
    while let Some((head, bytes)) = read_request(&mut stream, &mut buffer).await {
        let path = request_path(&head);
        let body = if bytes.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&bytes).expect("CLI request body must be JSON")
        };
        gateway.requests.lock().unwrap().push(Request {
            path: path.to_owned(),
            body: body.clone(),
        });

        if path == "/ws" && is_websocket_upgrade(&head) {
            serve_turn(stream, &head, &gateway).await;
            return;
        }

        let response = match path {
            "/api/health" => {
                json!({"service":"wing-gateway","status":"ok","version":"test","uptime":1})
            }
            "/api/settings/status" => {
                json!({"valid":true,"setup_mode":false,"problems":[],"fingerprint":"test"})
            }
            "/api/session/create" => json!({
                "session_id": NEW, "template_name": "default", "backend": "memory",
                "parent_session_id": body["parent_session_id"],
            }),
            "/api/session/resume" => {
                json!({"session_id":body["session_id"],"template_name":"default"})
            }
            "/api/session/info" => json!({
                "model":"test-model", "api_url":"http://stub", "tools":[], "total_tokens":0,
                "context_window_tokens":1024, "thinking":false, "yolo":false,
                "context_stats":{"message_count":0,"total_tokens":0},
            }),
            "/api/session/subscribe" => json!({"ok":true}),
            "/api/session/send" => {
                gateway.sent.notify_one();
                json!({"ok":true,"request_id":"req"})
            }
            "/api/wake/create" => json!({
                "created":true,"wake":{
                    "id":7,"kind":"session","on_events":"done,ask",
                    "source_session_id":body["source_session_id"],
                    "target_session_id":body["target_session_id"],
                },
            }),
            _ => {
                let _ = send_json_with_status(&mut stream, "404 Not Found", "{}").await;
                return;
            }
        };
        if send_json_with_status(&mut stream, "200 OK", &response.to_string())
            .await
            .is_err()
        {
            return;
        }
    }
}

async fn serve_turn(stream: TcpStream, head: &str, gateway: &Gateway) {
    let mut ws = upgrade_websocket(stream, head).await.unwrap();
    send_connected(&mut ws, "test").await.unwrap();
    gateway.sent.notified().await;
    let subscription = gateway
        .requests
        .lock()
        .unwrap()
        .iter()
        .find(|request| request.path == "/api/session/subscribe")
        .expect("stdio subscribed before sending")
        .body
        .clone();
    let mut events = ScriptedEvents {
        ws: &mut ws,
        subscription: Some(&subscription),
    };
    for kind in ["turn_started", "turn_result", "done"] {
        let mut frame = json!({
            "type":kind, "session_id":OLD, "created_at":"2026-01-01T00:00:00", "request_id":"req",
        });
        if kind == "turn_result" {
            frame["uuid"] = json!("result-1");
            frame["subtype"] = json!("success");
            frame["is_error"] = json!(false);
            frame["duration_ms"] = json!(1);
            frame["num_turns"] = json!(1);
            frame["result"] = json!(RESULT);
        }
        if events.send(frame).await.is_err() {
            return;
        }
    }
    wait_for_ws_disconnect(ws).await;
}

struct Home(PathBuf);

impl Drop for Home {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

async fn run(
    tag: &str,
    args: &[&str],
    parent: bool,
    input: Option<&str>,
) -> (Output, Vec<Request>) {
    let gateway = Arc::new(Gateway::default());
    let (home, _) = start_fake_gateway(
        "wing-misplaced-resume",
        tag,
        gateway.clone(),
        handle_connection,
    )
    .await;
    let home = Home(home);
    let mut command = wing_command(args, &home.0);
    command
        .env_clear()
        .env("HOME", &home.0)
        .env("USERPROFILE", &home.0)
        .env("WING_HOME", &home.0)
        .env("WING_GATEWAY_CMD", home.0.join("no-gateway"))
        .current_dir(&home.0);
    if let Some(profile) = std::env::var_os("LLVM_PROFILE_FILE") {
        command.env("LLVM_PROFILE_FILE", profile);
    }
    if parent {
        command.env("WING_SESSION_ID", PARENT);
    }
    if input.is_some() {
        command.stdin(Stdio::piped());
    }
    let mut child = command.spawn().unwrap();
    let output = tokio::time::timeout(RUN_TIMEOUT, async {
        if let Some(input) = input {
            child
                .stdin
                .take()
                .unwrap()
                .write_all(input.as_bytes())
                .await
                .unwrap();
        }
        child.wait_with_output().await.unwrap()
    })
    .await
    .unwrap_or_else(|_| panic!("wing {args:?} timed out"));
    let requests = std::mem::take(&mut *gateway.requests.lock().unwrap());
    (output, requests)
}

fn bodies<'a>(requests: &'a [Request], path: &str) -> Vec<&'a Value> {
    requests
        .iter()
        .filter(|request| request.path == path)
        .map(|request| &request.body)
        .collect()
}

fn assert_routing(requests: &[Request], target: &str, content: Option<&str>) {
    let creates = bodies(requests, "/api/session/create");
    let resumes = bodies(requests, "/api/session/resume");
    if target == NEW {
        assert_eq!(creates.len(), 1, "{requests:?}");
        assert!(resumes.is_empty(), "{requests:?}");
    } else {
        assert!(creates.is_empty(), "{requests:?}");
        assert_eq!(resumes.len(), 1, "{requests:?}");
        assert_eq!(resumes[0]["session_id"], target);
    }
    let sends = bodies(requests, "/api/session/send");
    if let Some(content) = content {
        assert_eq!(sends.len(), 1, "{requests:?}");
        assert_eq!(sends[0]["session_id"], target);
        assert_eq!(sends[0]["content"], content);
    } else {
        assert!(sends.is_empty(), "{requests:?}");
    }
}

fn resume_error(stderr: &str) -> bool {
    stderr.lines().count() == 1
        && stderr.contains("top-level -r/--resume only applies to stdio mode")
        && stderr.contains("wing run -r <SID> -p <TEXT>")
        && stderr.contains("wing -r <SID> -p <TEXT>")
        && !stderr.contains(OLD)
        && !stderr.contains(OTHER)
        && !stderr.contains(PROMPT)
}

#[tokio::test]
async fn rejects_misplaced_run_resume_before_any_request() {
    let mut failures = Vec::new();
    let prefixes: &[&[&str]] = &[
        &["-r", OLD, "run"],
        &["--resume", OLD, "run"],
        &["--resume=old-A", "run"],
        &["-rold-A", "run"],
        &["-r", OLD, "run", "-r", OTHER],
    ];
    for (index, prefix) in prefixes.iter().enumerate() {
        for json in [false, true] {
            let mut args = prefix.to_vec();
            args.extend(["-p", PROMPT]);
            if json {
                args.push("--json");
            }
            let (output, requests) = run(&format!("run-{index}-{json}"), &args, false, None).await;
            let stderr = String::from_utf8(output.stderr).unwrap();
            if output.status.code() != Some(1)
                || !output.stdout.is_empty()
                || !requests.is_empty()
                || !resume_error(&stderr)
            {
                failures.push(format!(
                    "{args:?}: exit={:?}, stdout={:?}, stderr={stderr:?}, requests={requests:?}",
                    output.status.code(),
                    String::from_utf8_lossy(&output.stdout)
                ));
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[tokio::test]
async fn rejects_other_misplaced_resume_forms_locally() {
    let cases: &[&[&str]] = &[
        &["-r", OLD, "run", "-p", PROMPT, "--json"],
        &["--resume=", "run", "-p", PROMPT],
        &["-r", OLD, "run", "-r", OLD, "-p", PROMPT],
        &["-r", OLD, "new"],
        &["-r", OLD, "resume", OTHER],
        &["-r", OLD],
        &["-r", OLD, "tui"],
    ];
    for (index, args) in cases.iter().enumerate() {
        let (output, requests) = run(&format!("other-{index}"), args, index == 0, None).await;
        assert_eq!(output.status.code(), Some(1), "{args:?}: {output:?}");
        assert!(output.stdout.is_empty(), "{args:?}: {output:?}");
        assert!(requests.is_empty(), "{args:?}: {requests:?}");
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert!(resume_error(&stderr), "{args:?}: {stderr}");
    }
}

#[tokio::test]
async fn preserves_previous_diagnostic_priority_and_help() {
    let cases: &[(&[&str], i32, &str)] = &[
        (
            &["--resume-session-at", "3", "-r", OLD, "run", "-p", PROMPT],
            1,
            "--resume-session-at",
        ),
        (
            &["--agent", "demo", "-r", OLD, "run", "-p", PROMPT],
            1,
            "top-level --agent",
        ),
        (&["-r", OLD, "run"], 2, "required arguments"),
    ];
    for (index, (args, code, expected)) in cases.iter().enumerate() {
        let (output, requests) = run(&format!("priority-{index}"), args, false, None).await;
        assert_eq!(output.status.code(), Some(*code), "{output:?}");
        assert!(output.stdout.is_empty(), "{output:?}");
        assert!(requests.is_empty(), "{requests:?}");
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert!(stderr.contains(expected), "{stderr}");
        assert!(!stderr.contains("top-level -r/--resume"), "{stderr}");
        if *code == 1 {
            assert_eq!(stderr.lines().count(), 1, "{stderr}");
        }
    }

    let (output, requests) = run("help", &["--help"], false, None).await;
    assert!(output.status.success(), "{output:?}");
    assert!(output.stderr.is_empty(), "{output:?}");
    assert!(requests.is_empty(), "{requests:?}");
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(
        stdout.contains("Resume an existing session by ID in stdio mode"),
        "{stdout}"
    );
    assert!(stdout.contains("wing run -r <SID> -p <TEXT>"), "{stdout}");
}

#[tokio::test]
async fn preserves_legal_subcommands_and_parent_notification() {
    for (target, prefix) in [(OLD, &["run", "-r", OLD][..]), (NEW, &["run"][..])] {
        for json in [false, true] {
            let mut args = prefix.to_vec();
            args.extend(["-p", PROMPT]);
            if json {
                args.push("--json");
            }
            let (output, requests) =
                run(&format!("legal-{target}-{json}"), &args, false, None).await;
            assert!(output.status.success(), "{output:?}");
            assert!(output.stderr.is_empty(), "{output:?}");
            assert_routing(&requests, target, Some(PROMPT));
            if json {
                let receipt: Value = serde_json::from_slice(&output.stdout).unwrap();
                assert_eq!(receipt["session_id"], target);
                assert_eq!(receipt["prompt"], PROMPT);
            } else {
                let stdout = String::from_utf8(output.stdout).unwrap();
                assert!(stdout.lines().any(|line| line.strip_prefix("session_id:").map(str::trim) == Some(target)), "{stdout}");
            }
        }
    }

    let (output, requests) = run(
        "parent",
        &["run", "-r", OLD, "-p", PROMPT, "--json"],
        true,
        None,
    )
    .await;
    assert!(output.status.success(), "{output:?}");
    assert!(output.stderr.is_empty(), "{output:?}");
    assert_routing(&requests, OLD, Some(PROMPT));
    let wake = bodies(&requests, "/api/wake/create");
    assert_eq!(wake.len(), 1, "{requests:?}");
    assert_eq!(wake[0]["source_session_id"], OLD);
    assert_eq!(wake[0]["target_session_id"], PARENT);
    let receipt: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(receipt["session_id"], OLD);
    assert_eq!(receipt["notify"]["target_session_id"], PARENT);

    for (tag, target, args) in [
        ("resume", OLD, &["resume", OLD][..]),
        ("new", NEW, &["new"][..]),
    ] {
        let (output, requests) = run(tag, args, false, None).await;
        assert!(output.status.success(), "{output:?}");
        assert_routing(&requests, target, None);
    }
}

#[tokio::test]
async fn preserves_both_stdio_resume_modes() {
    let resident_input = format!(
        "{}\n",
        json!({"type":"user","message":{"role":"user","content":PROMPT}})
    );
    let cases: &[(&str, &[&str], &str, Option<&str>)] = &[
        (
            "one-shot",
            &["-r", OLD, "-p", PROMPT, "--output-format", "json"],
            PROMPT,
            None,
        ),
        (
            "sdk",
            &[
                "-r",
                OLD,
                "--permission-mode",
                "bypassPermissions",
                "-p",
                "run",
                "--output-format",
                "json",
            ],
            "run",
            None,
        ),
        (
            "resident",
            &[
                "-r",
                OLD,
                "--input-format",
                "stream-json",
                "--output-format",
                "stream-json",
            ],
            PROMPT,
            Some(&resident_input),
        ),
    ];
    for (tag, args, content, input) in cases {
        let (output, requests) = run(tag, args, false, *input).await;
        assert!(output.status.success(), "{output:?}, {requests:?}");
        assert_eq!(
            String::from_utf8(output.stderr).unwrap().trim(),
            format!("session_id: {OLD}")
        );
        assert_routing(&requests, OLD, Some(content));
        let subscription = bodies(&requests, "/api/session/subscribe");
        assert_eq!(subscription.len(), 1, "{requests:?}");
        assert_eq!(subscription[0]["session_id"], OLD);
        let stdout = String::from_utf8(output.stdout).unwrap();
        let frames: Vec<Value> = stdout
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        let results: Vec<_> = frames
            .iter()
            .filter(|frame| frame["type"] == "result")
            .collect();
        assert_eq!(results.len(), 1, "{stdout}");
        assert_eq!(results[0]["subtype"], "success", "{stdout}");
        assert_eq!(results[0]["session_id"], OLD, "{stdout}");
        assert_eq!(results[0]["result"], RESULT, "{stdout}");
    }
}
