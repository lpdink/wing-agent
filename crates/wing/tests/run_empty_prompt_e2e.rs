//! Exercise `wing run` through the real binary with isolated configuration and a loopback stub.

#![cfg(unix)]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Output;
use std::sync::{Arc, Mutex};

use serde_json::{Value, json};
use tokio::net::TcpStream;

#[allow(dead_code)]
#[path = "common/e2e.rs"]
mod e2e;

use e2e::{
    RUN_TIMEOUT, read_request, request_path, scratch_home, send_json_with_status,
    start_fake_gateway, wing_command,
};

const OLD: &str = "old-A";
const NEW: &str = "new-A";
const PARENT: &str = "parent-A";
const REFRESH: &[&str] = &[
    "-r",
    OLD,
    "--tag",
    "night",
    "--notify-to",
    PARENT,
    "--notify-prompt",
    "NEW",
];
const DEFAULT_NOTIFY: &[&str] = &["-r", OLD, "--tag", "night", "--notify-prompt", "NEW"];
const DIAGNOSTIC: &str =
    "wing run error: -p/--prompt is empty. No gateway was contacted. Provide a task prompt.\n";
const SEND: &str = "/api/session/send";
const REFRESH_TRACE: &[&str] = &[
    "/api/health",
    "/api/session/resume",
    "/api/session/tag",
    "/api/wake/create",
    SEND,
    "/api/session/info",
];

#[derive(Debug, PartialEq)]
struct SessionState {
    tags: Vec<String>,
    wakes: Vec<Value>,
}

impl Default for SessionState {
    fn default() -> Self {
        Self {
            tags: vec!["old".into()],
            wakes: vec![json!({
                "id": 7, "kind": "session", "source_session_id": OLD, "target_session_id": PARENT,
                "on_events": "done,ask", "state": "active", "prompt": "KEEP",
            })],
        }
    }
}

#[derive(Debug, Default)]
struct Gateway {
    state: SessionState,
    requests: Vec<(String, Value)>,
}

impl Gateway {
    fn reply(&mut self, path: &str, body: &Value) -> (&'static str, Value) {
        let reply = match path {
            "/api/health" => json!({
                "service": "wing-gateway", "status": "ok", "version": "test", "uptime": 1,
            }),
            "/api/session/create" => json!({
                "session_id": NEW, "template_name": "executor", "backend": "file",
            }),
            "/api/session/resume" => json!({"session_id": OLD, "template_name": "executor"}),
            "/api/session/tag" => {
                let added: Vec<String> = serde_json::from_value(body["add"].clone()).unwrap();
                self.state.tags.extend(added.iter().cloned());
                json!({"ok": true, "session_id": OLD, "tags": self.state.tags, "added": added, "removed": []})
            }
            "/api/wake/create" => {
                let events = body["on_events"].as_str().unwrap_or("done,ask");
                let existing = self.state.wakes.iter_mut().find(|wake| {
                    wake["source_session_id"] == body["source_session_id"]
                        && wake["target_session_id"] == body["target_session_id"]
                        && wake["on_events"] == events
                        && wake["state"] == "active"
                });
                if let Some(wake) = existing {
                    if let Some(prompt) = body.get("prompt") {
                        wake["prompt"] = prompt.clone();
                    }
                    json!({"created": false, "wake": wake})
                } else {
                    let mut wake = body.clone();
                    wake["id"] = json!(8);
                    wake["on_events"] = json!(events);
                    wake["state"] = json!("active");
                    self.state.wakes.push(wake.clone());
                    json!({"created": true, "wake": wake})
                }
            }
            "/api/wake/cancel" => {
                let wake = self
                    .state
                    .wakes
                    .iter_mut()
                    .find(|wake| wake["id"] == body["id"])
                    .unwrap();
                wake["state"] = json!("canceled");
                json!({"ok": true, "canceled": true})
            }
            SEND => {
                let error = match (body.get("tool_call_id"), body["content"].as_str().unwrap()) {
                    (None, "") => "message content or media is required",
                    (Some(id), _) if id == "" => "no pending ask matches tool_call_id",
                    (_, "reject") => "fixture rejected a nonempty prompt",
                    _ => return ("200 OK", json!({"ok": true, "request_id": "sent"})),
                };
                return ("400 Bad Request", json!({"detail": error}));
            }
            "/api/session/info" => json!({
                "model": "fixture", "api_url": "http://fixture", "tools": [], "total_tokens": 0,
                "thinking": false, "yolo": true, "tags": self.state.tags,
                "context_stats": {"message_count": 0, "total_tokens": 0},
            }),
            _ => {
                return (
                    "404 Not Found",
                    json!({"detail": "unexpected fixture request"}),
                );
            }
        };
        ("200 OK", reply)
    }

    fn paths(&self) -> Vec<&str> {
        self.requests
            .iter()
            .map(|(path, _)| path.as_str())
            .collect()
    }

    fn only_send(&self, expected: Value) {
        let sends: Vec<_> = self
            .requests
            .iter()
            .filter(|(path, _)| path == SEND)
            .map(|(_, body)| body)
            .collect();
        assert_eq!(sends, [&expected]);
    }
}

async fn serve(mut stream: TcpStream, gateway: Arc<Mutex<Gateway>>) {
    let mut buffer = Vec::new();
    while let Some((head, body)) = read_request(&mut stream, &mut buffer).await {
        let path = request_path(&head);
        let body = if body.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&body).unwrap()
        };
        let (status, reply) = {
            let mut gateway = gateway.lock().unwrap();
            let reply = gateway.reply(path, &body);
            gateway.requests.push((path.into(), body));
            reply
        };
        if send_json_with_status(&mut stream, status, &reply.to_string())
            .await
            .is_err()
        {
            return;
        }
    }
}

struct Fixture {
    home: PathBuf,
    gateway: Arc<Mutex<Gateway>>,
}

impl Fixture {
    async fn warm(tag: &str) -> Self {
        let gateway = Arc::new(Mutex::new(Gateway::default()));
        let (home, _) = start_fake_gateway("wing-run-empty", tag, gateway.clone(), serve).await;
        Self { home, gateway }
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.home);
    }
}

async fn run(home: &Path, args: &[&str], json: bool, parent: Option<&str>) -> (Output, bool) {
    let sentinel = home.join("start-gateway");
    fs::write(
        &sentinel,
        "#!/bin/sh\nprintf started > \"$WING_HOME/started\"\nexit 1\n",
    )
    .unwrap();
    fs::set_permissions(&sentinel, fs::Permissions::from_mode(0o700)).unwrap();
    let mut cmd = wing_command(&["run"], home);
    cmd.env_clear()
        .current_dir(home)
        .env("HOME", home)
        .env("WING_HOME", home)
        .env("WING_GATEWAY_CMD", sentinel)
        .env("TOKIO_WORKER_THREADS", "2")
        .args(args);
    // Coverage runs collect the instrumented CLI child's profile with the test runner's profiles.
    if let Some(profile) = std::env::var_os("LLVM_PROFILE_FILE") {
        cmd.env("LLVM_PROFILE_FILE", profile);
    }
    if let Some(parent) = parent {
        cmd.env("WING_SESSION_ID", parent);
    }
    if json {
        cmd.arg("--json");
    }
    let output = tokio::time::timeout(RUN_TIMEOUT, cmd.output())
        .await
        .unwrap_or_else(|_| panic!("wing run {args:?}, json={json} timed out"))
        .unwrap();
    (output, home.join("started").exists())
}

fn is_local_rejection(output: &Output) -> bool {
    output.status.code() == Some(1)
        && output.stdout.is_empty()
        && output.stderr == DIAGNOSTIC.as_bytes()
}

#[tokio::test]
async fn empty_inbox_prompt_never_contacts_a_running_gateway() {
    let groups: [&[&str]; 4] = [
        &[],
        &["--notify-to", PARENT],
        REFRESH,
        &["-r", OLD, "--tag", "night", "--no-notify"],
    ];
    let spellings: [&[&str]; 4] = [&["-p", ""], &["--prompt", ""], &["-p="], &["--prompt="]];
    let mut failures = Vec::new();
    for (group, options) in groups.iter().enumerate() {
        for (spelling, prompt) in spellings.iter().enumerate() {
            let args = [*options, *prompt].concat();
            for json in [false, true] {
                let fixture = Fixture::warm(&format!("matrix-{group}-{spelling}-{json}")).await;
                let (output, started) = run(&fixture.home, &args, json, None).await;
                let gateway = fixture.gateway.lock().unwrap();
                if !is_local_rejection(&output)
                    || started
                    || !gateway.requests.is_empty()
                    || gateway.state != SessionState::default()
                {
                    failures.push(format!(
                        "{args:?}, json={json}: {output:?}, started={started}, paths={:?}, state={:?}",
                        gateway.paths(), gateway.state,
                    ));
                }
            }
        }
    }
    assert!(
        failures.is_empty(),
        "{} failing cases:\n{}",
        failures.len(),
        failures.join("\n")
    );
}

#[tokio::test]
async fn empty_inbox_prompt_does_not_start_a_gateway() {
    let home = scratch_home("wing-run-empty", "cold");
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    fs::write(
        home.join("core/config.yaml"),
        format!("gateway:\n  host: 127.0.0.1\n  port: {port}\n"),
    )
    .unwrap();
    drop(listener);
    let (output, started) = run(&home, &["-p", ""], false, None).await;
    fs::remove_dir_all(&home).unwrap();
    assert!(
        is_local_rejection(&output) && !started,
        "{output:?}, started={started}"
    );
}

#[tokio::test]
async fn run_preserves_reply_whitespace_dispatch_and_clap_behavior() {
    for json in [false, true] {
        for (content, id, code) in [
            ("", Some("tc-empty"), 0),
            ("   ", None, 0),
            ("\n", None, 0),
            ("", Some(""), 1),
        ] {
            let fixture = Fixture::warm("send-control").await;
            let mut args = vec!["-r", OLD, "-p", content];
            let mut expected = json!({"session_id": OLD, "content": content});
            if let Some(id) = id {
                args.extend(["--tool-call-id", id, "--notify-to", PARENT]);
                expected["tool_call_id"] = json!(id);
            }
            let (output, started) = run(&fixture.home, &args, json, None).await;
            assert_eq!(output.status.code(), Some(code), "{args:?}: {output:?}");
            assert!(!started);
            let gateway = fixture.gateway.lock().unwrap();
            gateway.only_send(expected);
            assert!(!gateway.paths().contains(&"/api/wake/create"));
            if code == 0 {
                assert_success_receipt(&output, json);
            } else {
                assert_gateway_failure(&output, "no pending ask matches tool_call_id");
            }
        }

        let fixture = Fixture::warm("missing-prompt").await;
        let (output, started) = run(&fixture.home, &[], json, None).await;
        assert_eq!(output.status.code(), Some(2), "{output:?}");
        assert!(output.stdout.is_empty() && !started);
        assert!(
            String::from_utf8_lossy(&output.stderr).contains("--prompt <PROMPT>"),
            "{output:?}"
        );
        assert!(fixture.gateway.lock().unwrap().requests.is_empty());

        assert_refresh("explicit-notify-control", REFRESH, json, None).await;
    }
}

fn assert_success_receipt(output: &Output, json: bool) {
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    if json {
        let receipt: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(receipt["session_id"], OLD);
    } else {
        assert!(
            String::from_utf8_lossy(&output.stdout).contains(OLD),
            "{output:?}"
        );
    }
}

async fn assert_refresh(tag: &str, options: &[&str], json: bool, parent: Option<&str>) {
    let fixture = Fixture::warm(tag).await;
    let args = [options, &["-p", "go"]].concat();
    let (output, started) = run(&fixture.home, &args, json, parent).await;
    assert!(!started);
    assert_success_receipt(&output, json);
    let gateway = fixture.gateway.lock().unwrap();
    assert_eq!(gateway.paths(), REFRESH_TRACE);
    let mut expected = json!({"session_id": OLD, "content": "go"});
    if let Some(parent) = parent {
        expected["origin_session_id"] = json!(parent);
        assert_eq!(gateway.requests[3].1["cycle_guard"], true);
    }
    gateway.only_send(expected);
    let mut expected_state = SessionState::default();
    expected_state.tags.push("night".into());
    expected_state.wakes[0]["prompt"] = json!("NEW");
    assert_eq!(gateway.state, expected_state);
    if json {
        let receipt: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(receipt["notify"]["id"], 7);
        assert_eq!(receipt["notify"]["target_session_id"], PARENT);
        assert_eq!(receipt["notify"]["on_events"], "done,ask");
    }
}

#[tokio::test]
async fn default_notification_refresh_only_runs_for_a_nonempty_prompt() {
    for json in [false, true] {
        let fixture = Fixture::warm("default-notify-empty").await;
        let args = [DEFAULT_NOTIFY, &["-p", ""]].concat();
        let (output, started) = run(&fixture.home, &args, json, Some(PARENT)).await;
        assert!(
            is_local_rejection(&output) && !started,
            "{output:?}, started={started}"
        );
        {
            let gateway = fixture.gateway.lock().unwrap();
            assert!(gateway.requests.is_empty(), "{gateway:?}");
            assert_eq!(gateway.state, SessionState::default());
        }
        assert_refresh("default-notify-control", DEFAULT_NOTIFY, json, Some(PARENT)).await;
    }
}

fn assert_gateway_failure(output: &Output, detail: &str) {
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert!(output.stdout.is_empty(), "{output:?}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("wing run error: Failed to send prompt:") && stderr.contains(detail),
        "{stderr}"
    );
}

#[tokio::test]
async fn nonempty_gateway_rejection_keeps_send_error_and_cancels_new_wake() {
    for json in [false, true] {
        let fixture = Fixture::warm("rejected-send").await;
        let (output, started) = run(
            &fixture.home,
            &["--notify-to", PARENT, "-p", "reject"],
            json,
            None,
        )
        .await;
        assert_gateway_failure(&output, "fixture rejected a nonempty prompt");
        assert!(!started);
        let gateway = fixture.gateway.lock().unwrap();
        assert_eq!(
            gateway.paths(),
            [
                "/api/health",
                "/api/session/create",
                "/api/wake/create",
                SEND,
                "/api/wake/cancel"
            ]
        );
        gateway.only_send(json!({"session_id": NEW, "content": "reject"}));
        assert_eq!(gateway.requests[4].1, json!({"id": 8}));
        assert_eq!(gateway.state.wakes[1]["state"], "canceled");
    }
}
