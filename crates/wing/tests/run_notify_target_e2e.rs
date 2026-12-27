//! Exercise notification decisions through the CLI and a loopback-only fake gateway.

#[allow(dead_code)]
#[path = "common/e2e.rs"]
mod e2e;

use std::path::PathBuf;
use std::process::Output;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};
use tokio::net::TcpStream;

const PARENT: &str = "parent-1";
const CHILD: &str = "child-1";
const NEW_SESSION: &str = "new-1";
const EMPTY: &str = "off (empty --notify-to, registration skipped)";
const NO_PARENT: &str = "off (no parent session)";
const NO_NOTIFY: &str = "off (--no-notify)";
const ANSWERING: &str = "off (answering an ask: the dispatch-time trigger is still armed)";

struct Request {
    path: String,
    body: Value,
}

struct State {
    requests: Vec<Request>,
    subscription_prompt: String,
    reject_send: bool,
}

struct Stub {
    dir: PathBuf,
    state: Arc<Mutex<State>>,
}

impl Stub {
    async fn start(tag: &str) -> Self {
        let state = Arc::new(Mutex::new(State {
            requests: Vec::new(),
            subscription_prompt: "OLD".into(),
            reject_send: false,
        }));
        let (dir, _) =
            e2e::start_fake_gateway("wing-run-notify-target", tag, state.clone(), handle).await;
        Self { dir, state }
    }

    async fn run(&self, options: &[&str], caller: Option<&str>, reject_send: bool) -> Dispatch {
        {
            let mut state = self.state.lock().unwrap();
            state.requests.clear();
            state.subscription_prompt = "OLD".into();
            state.reject_send = reject_send;
        }
        let mut args = vec!["run", "-p", "TASK", "--notify-prompt", "NEW"];
        args.extend_from_slice(options);
        let mut command = e2e::wing_command(&args, &self.dir);
        command
            .env_clear()
            .env("HOME", &self.dir)
            .env("WING_HOME", &self.dir)
            .env("WING_GATEWAY_CMD", self.dir.join("disabled-gateway"))
            .current_dir(&self.dir);
        if let Some(caller) = caller {
            command.env("WING_SESSION_ID", caller);
        }
        if let Some(profile) = std::env::var_os("LLVM_PROFILE_FILE") {
            command.env("LLVM_PROFILE_FILE", profile);
        }
        let output = tokio::time::timeout(Duration::from_secs(3), command.output())
            .await
            .unwrap_or_else(|_| panic!("wing {args:?} timed out (caller: {caller:?})"))
            .unwrap();
        let mut state = self.state.lock().unwrap();
        Dispatch {
            label: format!("{args:?}, caller: {caller:?}"),
            output,
            requests: std::mem::take(&mut state.requests),
            subscription_prompt: state.subscription_prompt.clone(),
        }
    }
}

impl Drop for Stub {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

async fn handle(mut stream: TcpStream, state: Arc<Mutex<State>>) {
    let mut buffer = Vec::new();
    while let Some((head, body)) = e2e::read_request(&mut stream, &mut buffer).await {
        let path = e2e::request_path(&head);
        let method = head.split_whitespace().next().unwrap();
        let body = if body.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&body).unwrap()
        };
        let (status, reply) = {
            let mut state = state.lock().unwrap();
            let response = route(method, path, &body, &mut state);
            state.requests.push(Request {
                path: path.into(),
                body,
            });
            response
        };
        if e2e::send_json_with_status(&mut stream, status, &reply.to_string())
            .await
            .is_err()
        {
            return;
        }
    }
}

fn route(method: &str, path: &str, body: &Value, state: &mut State) -> (&'static str, Value) {
    let reply = match (method, path) {
        ("GET", "/api/health") => {
            json!({"service": "wing-gateway", "status": "ok", "version": "test", "uptime": 1})
        }
        ("POST", "/api/session/create") => json!({
            "session_id": NEW_SESSION, "template_name": "default", "backend": "file",
            "parent_session_id": body["parent_session_id"],
        }),
        ("POST", "/api/session/resume") => json!({"session_id": CHILD}),
        ("POST", "/api/session/send") if state.reject_send => {
            return (
                "400 Bad Request",
                json!({"detail": "fixture rejected TASK"}),
            );
        }
        ("POST", "/api/session/send") => json!({"ok": true, "request_id": "req-1"}),
        ("GET", "/api/session/info") => json!({
            "model": "fake-model", "api_url": "http://stub", "tools": [], "total_tokens": 0,
            "context_window_tokens": 100, "thinking": false, "yolo": true,
            "context_stats": {"message_count": 0, "total_tokens": 0},
        }),
        ("POST", "/api/wake/create") => {
            let events = body["on_events"].as_str().unwrap_or("done,ask");
            let refresh = body["source_session_id"] == CHILD
                && body["target_session_id"] == PARENT
                && events == "done,ask";
            if let (true, Some(prompt)) = (refresh, body["prompt"].as_str()) {
                state.subscription_prompt = prompt.into();
            }
            json!({"created": !refresh, "wake": {
                "id": if refresh { 7 } else { 8 }, "kind": "session", "on_events": events,
                "target_session_id": body["target_session_id"],
                "source_session_id": body["source_session_id"], "prompt": body["prompt"],
                "state": "active", "fire_count": 0, "created_at": "2026-01-01T00:00:00",
            }})
        }
        _ => {
            return (
                "404 Not Found",
                json!({"detail": "unexpected fixture request"}),
            );
        }
    };
    ("200 OK", reply)
}

#[derive(Clone, Copy)]
enum Notify<'a> {
    Off(&'a str),
    Target(&'a str),
}

struct Dispatch {
    label: String,
    output: Output,
    requests: Vec<Request>,
    subscription_prompt: String,
}

impl Dispatch {
    fn assert_requests(
        &self,
        resume: bool,
        caller: Option<&str>,
        target: Option<&str>,
        tool_call_id: Option<&str>,
        rejected: bool,
    ) {
        let label = &self.label;
        let session = if resume { CHILD } else { NEW_SESSION };
        let start = if resume {
            "/api/session/resume"
        } else {
            "/api/session/create"
        };
        let mut expected = vec!["/api/health", start];
        if target.is_some() {
            expected.push("/api/wake/create");
        }
        expected.push("/api/session/send");
        if !rejected {
            expected.push("/api/session/info");
        }
        let paths: Vec<_> = self.requests.iter().map(|req| req.path.as_str()).collect();
        assert_eq!(paths, expected, "{label}");
        let [_, open, rest @ ..] = self.requests.as_slice() else {
            unreachable!()
        };
        if resume {
            assert_eq!(open.body["session_id"], CHILD, "{label}");
            assert_eq!(open.body.get("parent_session_id"), None, "{label}");
        } else {
            assert_eq!(
                open.body.get("parent_session_id").and_then(Value::as_str),
                caller,
                "{label}"
            );
        }
        let send = if let Some(target) = target {
            let wake = &rest[0].body;
            assert_eq!(wake["target_session_id"], target, "{label}");
            assert_eq!(wake["source_session_id"], session, "{label}");
            assert_eq!(wake["prompt"], "NEW", "{label}");
            assert_eq!(
                wake.get("cycle_guard"),
                (caller == Some(target)).then_some(&Value::Bool(true)),
                "{label}"
            );
            &rest[1].body
        } else {
            &rest[0].body
        };
        assert_eq!(send["session_id"], session, "{label}");
        assert_eq!(send["content"], "TASK", "{label}");
        assert_eq!(
            send.get("origin_session_id"),
            caller.map(json_string).as_ref(),
            "{label}"
        );
        assert_eq!(
            send.get("tool_call_id"),
            tool_call_id.map(json_string).as_ref(),
            "{label}"
        );
        let prompt = if resume && target == Some(PARENT) {
            "NEW"
        } else {
            "OLD"
        };
        assert_eq!(self.subscription_prompt, prompt, "{label}");
    }

    fn assert_receipt(&self, json: bool, resume: bool, notify: Notify<'_>) {
        let label = &self.label;
        let stdout = String::from_utf8_lossy(&self.output.stdout);
        let session = if resume { CHILD } else { NEW_SESSION };
        assert!(
            self.output.status.success() && self.output.stderr.is_empty(),
            "{label}: {:?}",
            self.output
        );
        if json {
            let receipt: Value = serde_json::from_str(&stdout).unwrap();
            assert_eq!(receipt["session_id"], session, "{label}");
            assert_eq!(receipt["prompt"], "TASK", "{label}");
            match notify {
                Notify::Off(reason) => {
                    assert_eq!(receipt["notify_off"], reason, "{label}");
                    assert!(receipt.get("notify").is_none(), "{label}: {receipt}");
                }
                Notify::Target(target) => {
                    assert_eq!(receipt["notify"]["target_session_id"], target, "{label}");
                    assert_eq!(receipt["notify"]["on_events"], "done,ask", "{label}");
                    assert!(receipt.get("notify_off").is_none(), "{label}: {receipt}");
                }
            }
        } else {
            assert!(
                stdout
                    .lines()
                    .any(|line| line == format!("session_id:  {session}")),
                "{label}: {stdout}"
            );
            let lines: Vec<_> = stdout
                .lines()
                .filter_map(|line| line.strip_prefix("notify:").map(str::trim))
                .collect();
            match notify {
                Notify::Off(reason) => assert_eq!(lines, [reason], "{label}: {stdout}"),
                Notify::Target(target) => {
                    let id = if resume && target == PARENT { 7 } else { 8 };
                    assert_eq!(
                        lines,
                        [format!("#{id} → {target} (on done,ask)")],
                        "{label}: {stdout}"
                    );
                }
            }
        }
    }
}

fn json_string(text: &str) -> Value {
    Value::String(text.into())
}

#[tokio::test]
async fn empty_targets_skip_registration_on_create_and_resume() {
    let stub = Stub::start("empty").await;
    let forms: [&[&str]; 4] = [
        &["--notify-to", ""],
        &["--notify-to="],
        &["--notify-to", " \t "],
        &["--notify-to=\u{3000}"],
    ];
    for caller in [None, Some(PARENT)] {
        for resume in [false, true] {
            for json in [false, true] {
                for form in forms {
                    let mut args = form.to_vec();
                    if resume {
                        args.extend(["-r", CHILD]);
                    }
                    if json {
                        args.push("--json");
                    }
                    let dispatch = stub.run(&args, caller, false).await;
                    dispatch.assert_requests(resume, caller, None, None, false);
                    dispatch.assert_receipt(json, resume, Notify::Off(EMPTY));
                }
            }
        }
    }
}

#[tokio::test]
async fn omitted_and_explicit_targets_and_priority_keep_their_meaning() {
    let stub = Stub::start("controls").await;
    for caller in [None, Some(PARENT)] {
        let default = caller.map_or(Notify::Off(NO_PARENT), Notify::Target);
        let cases: [(&[&str], Notify<'_>, Option<&str>); 5] = [
            (&[], default, None),
            (&["--notify-to", "  dest  "], Notify::Target("dest"), None),
            (&["--notify-to", PARENT], Notify::Target(PARENT), None),
            (
                &["--notify-to=", "--no-notify"],
                Notify::Off(NO_NOTIFY),
                None,
            ),
            (
                &["--notify-to=", "--tool-call-id", "call-1"],
                Notify::Off(ANSWERING),
                Some("call-1"),
            ),
        ];
        for (extra, notify, tool_call_id) in cases {
            let mut args = vec!["-r", CHILD, "--json"];
            args.extend_from_slice(extra);
            let dispatch = stub.run(&args, caller, false).await;
            let target = match notify {
                Notify::Off(_) => None,
                Notify::Target(target) => Some(target),
            };
            dispatch.assert_requests(true, caller, target, tool_call_id, false);
            dispatch.assert_receipt(true, true, notify);
        }
    }
    let dispatch = stub
        .run(
            &[
                "-r",
                CHILD,
                "--json",
                "--notify-to=",
                "--tool-call-id",
                "call-1",
                "--no-notify",
            ],
            Some(PARENT),
            false,
        )
        .await;
    dispatch.assert_requests(true, Some(PARENT), None, Some("call-1"), false);
    dispatch.assert_receipt(true, true, Notify::Off(NO_NOTIFY));

    let dispatch = stub
        .run(&["-r", CHILD, "--notify-to"], Some(PARENT), false)
        .await;
    assert_eq!(
        dispatch.output.status.code(),
        Some(2),
        "{:?}",
        dispatch.output
    );
    assert!(dispatch.output.stdout.is_empty());
    assert!(String::from_utf8_lossy(&dispatch.output.stderr).contains("--notify-to"));
    assert!(dispatch.requests.is_empty());
}

#[tokio::test]
async fn empty_target_does_not_hide_send_rejection() {
    let stub = Stub::start("rejected").await;
    let dispatch = stub
        .run(&["-r", CHILD, "--notify-to=", "--json"], Some(PARENT), true)
        .await;
    dispatch.assert_requests(true, Some(PARENT), None, None, true);
    assert!(!dispatch.output.status.success(), "{:?}", dispatch.output);
    assert!(dispatch.output.stdout.is_empty());
    assert!(String::from_utf8_lossy(&dispatch.output.stderr).contains("fixture rejected TASK"));
}
