//! Exercise explicit registration against a loopback gateway that can lose the receipt.

use std::path::Path;
use std::sync::{Arc, Mutex};

use serde_json::{Value, json};
use tokio::io::AsyncWriteExt;
use tokio::net::TcpStream;

#[allow(dead_code)]
#[path = "common/e2e.rs"]
mod e2e;

use e2e::{
    RUN_TIMEOUT, read_request, request_target, send_json_with_status, start_fake_gateway,
    wing_command,
};

const PROMPT: &str = "SYNTH-MARK";
const TARGET: &str = "target-synth";
const SOURCE: &str = "source-synth";
const UNKNOWN: &str = "registration outcome unknown";

#[derive(Clone, Copy, Debug)]
enum Receipt {
    CloseBeforeWrite,
    CloseAfterWrite,
    BadBody,
    Truncated,
    Unconfirmed(&'static str),
    Rejected(&'static str),
    MethodNotAllowed,
    SetupMode,
    Confirmed,
}

#[derive(Debug)]
struct Row {
    data: Value,
    remaining: i64,
}

struct Gateway {
    receipt: Receipt,
    rows: Vec<Row>,
    requests: Vec<String>,
    fail_list_and_cancel: bool,
}

impl Gateway {
    fn new(receipt: Receipt) -> Self {
        Self {
            receipt,
            rows: Vec::new(),
            requests: Vec::new(),
            fail_list_and_cancel: false,
        }
    }

    fn persist(&mut self, request: &Value) -> Value {
        let timer = request["kind"] == "timer";
        let events = request["on_events"].as_str().unwrap_or("done,ask");
        let existing = (!timer)
            .then(|| {
                self.rows.iter_mut().find(|row| {
                    row.data["source_session_id"] == request["source_session_id"]
                        && row.data["target_session_id"] == request["target_session_id"]
                        && row.data["on_events"] == events
                })
            })
            .flatten();
        if let Some(row) = existing {
            if let Some(prompt) = request.get("prompt") {
                row.data["prompt"] = prompt.clone();
            }
            if let Some(times) = request["times"].as_i64() {
                row.remaining = times;
            }
            return json!({"wake": row.data, "created": false});
        }
        let one_shot = request["spec"]
            .as_str()
            .is_some_and(|spec| spec.starts_with("in:"));
        let data = json!({
            "id": self.rows.len() + 1, "kind": request["kind"],
            "target_session_id": request["target_session_id"], "source_session_id": request["source_session_id"],
            "on_events": events, "spec": request["spec"], "prompt": request["prompt"],
            "state": if one_shot { "done" } else { "active" }, "fire_count": i64::from(one_shot),
            "created_at": "2026-01-01T00:00:00", "last_fire_at": if one_shot { Some("2026-01-01T00:01:00") } else { None },
        });
        self.rows.push(Row {
            data: data.clone(),
            remaining: request["times"].as_i64().unwrap_or(1),
        });
        json!({"wake": data, "created": true})
    }
}

enum Reply {
    Close,
    Truncated(Value),
    Json(&'static str, Value),
}

impl Gateway {
    fn reply(&mut self, method: &str, target: &str, body: &[u8]) -> Reply {
        self.requests.push(format!("{method} {target}"));
        let (status, value) = match (method, target) {
            ("GET", "/api/health") => (
                "200 OK",
                json!({"service": "wing-gateway", "status": "ok", "version": "test", "uptime": 1}),
            ),
            ("POST", "/api/wake/create") => {
                let request: Value = serde_json::from_slice(body).unwrap();
                return self.create(&request);
            }
            ("GET", "/api/wake/list" | "/api/wake/list?all=true") if !self.fail_list_and_cancel => {
                let rows: Vec<&Value> = self
                    .rows
                    .iter()
                    .rev()
                    .filter(|row| target.ends_with("all=true") || row.data["state"] == "active")
                    .map(|row| &row.data)
                    .collect();
                ("200 OK", json!({"wakes": rows}))
            }
            ("GET", "/api/wake/list") | ("POST", "/api/wake/cancel") => (
                "500 Internal Server Error",
                json!({"detail": "synthetic read or cancel failure"}),
            ),
            _ => panic!("unexpected request {method} {target}"),
        };
        Reply::Json(status, value)
    }

    fn create(&mut self, request: &Value) -> Reply {
        use Receipt::*;
        match self.receipt {
            CloseBeforeWrite => return Reply::Close,
            Rejected(status) => {
                return Reply::Json(status, json!({"detail": "synthetic rejection"}));
            }
            MethodNotAllowed => {
                return Reply::Json(
                    "405 Method Not Allowed",
                    json!({"error": "method_not_allowed", "detail": "synthetic method rejection"}),
                );
            }
            SetupMode => {
                return Reply::Json(
                    "503 Service Unavailable",
                    json!({"error": "setup_mode", "detail": "synthetic setup rejection"}),
                );
            }
            _ => {}
        }
        let reply = self.persist(request);
        match self.receipt {
            CloseAfterWrite => Reply::Close,
            BadBody => Reply::Json("200 OK", json!({})),
            Truncated => Reply::Truncated(reply),
            Unconfirmed(status) => Reply::Json(
                status,
                json!({"detail": format!("reflected prompt: {PROMPT}")}),
            ),
            Confirmed => Reply::Json("200 OK", reply),
            _ => unreachable!("pre-write outcomes handled above"),
        }
    }
}

async fn handle(mut stream: TcpStream, state: Arc<Mutex<Gateway>>) {
    let mut buffer = Vec::new();
    while let Some((head, body)) = read_request(&mut stream, &mut buffer).await {
        let target = request_target(&head);
        let method = head.split_whitespace().next().unwrap();
        let reply = state.lock().unwrap().reply(method, target, &body);
        let (status, payload) = match reply {
            Reply::Close => return,
            Reply::Truncated(payload) => {
                let payload = payload.to_string();
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
                    payload.len() + 10
                );
                stream.write_all(response.as_bytes()).await.unwrap();
                return;
            }
            Reply::Json(status, payload) => (status, payload),
        };
        if send_json_with_status(&mut stream, status, &payload.to_string())
            .await
            .is_err()
        {
            return;
        }
    }
}

async fn run(args: &[&str], home: &Path) -> (i32, String, String) {
    let mut command = wing_command(args, home);
    command
        .env_clear()
        .env("HOME", home)
        .env("WING_HOME", home)
        .current_dir(home);
    if let Some(profile_file) = std::env::var_os("LLVM_PROFILE_FILE") {
        command.env("LLVM_PROFILE_FILE", profile_file);
    }
    let output = tokio::time::timeout(RUN_TIMEOUT, command.output())
        .await
        .unwrap_or_else(|_| panic!("`wing {args:?}` did not exit in {}s", RUN_TIMEOUT.as_secs()))
        .unwrap();
    (
        output.status.code().unwrap_or(-1),
        String::from_utf8(output.stdout).unwrap(),
        String::from_utf8(output.stderr).unwrap(),
    )
}

fn create_args(command: &str) -> Vec<&str> {
    let mut args = if command == "wake" {
        vec!["wake", "--every", "30m"]
    } else {
        vec!["watch", SOURCE, "--on", "done"]
    };
    args.extend(["--to", TARGET, "--times", "3", "-p", PROMPT]);
    args
}

fn assert_unknown(command: &str, stderr: &str, context: &str) {
    assert!(
        stderr.starts_with(&format!("wing {command} error: ")),
        "{stderr}"
    );
    assert_eq!(stderr.lines().count(), 1, "{stderr}");
    assert_eq!(stderr.matches(UNKNOWN).count(), 1, "{stderr}");
    assert_eq!(
        stderr
            .matches(&format!("wing {command} --list --all --json"))
            .count(),
        1,
        "{stderr}"
    );
    assert!(
        stderr.contains(TARGET) && stderr.contains(context),
        "{stderr}"
    );
    assert!(
        stderr.contains("An empty result does not guarantee a safe retry"),
        "{stderr}"
    );
    assert!(!stderr.contains(PROMPT), "{stderr}");
    if command == "wake" {
        assert!(stderr.contains("register a duplicate"), "{stderr}");
    } else {
        assert!(
            stderr.contains(SOURCE) && stderr.contains("created or refreshed"),
            "{stderr}"
        );
        assert!(
            stderr.contains("reset the delivery limit or prompt if you pass those options again"),
            "{stderr}"
        );
    }
}

#[tokio::test]
async fn registration_receipt_matrix() {
    use Receipt::*;
    let cases = [
        (CloseBeforeWrite, Some("interrupted")),
        (CloseAfterWrite, Some("interrupted")),
        (BadBody, Some("invalid response body")),
        (Truncated, Some("response body")),
        (
            Unconfirmed("500 Internal Server Error"),
            Some("API error (500)"),
        ),
        (
            Unconfirmed("503 Service Unavailable"),
            Some("API error (503)"),
        ),
        (Rejected("400 Bad Request"), None),
        (Rejected("404 Not Found"), None),
        (MethodNotAllowed, None),
        (SetupMode, None),
        (Confirmed, None),
        (Rejected("409 Conflict"), None),
        (Rejected("422 Unprocessable Entity"), None),
        (Unconfirmed("408 Request Timeout"), Some("API error (408)")),
    ];
    let state = Arc::new(Mutex::new(Gateway::new(Confirmed)));
    let (home, _) = start_fake_gateway("wing-wake-receipt", "matrix", state.clone(), handle).await;
    for command in ["wake", "watch"] {
        for include_json in [false, true] {
            for (receipt, reason) in cases {
                let mut args = create_args(command);
                if include_json {
                    args.push("--json");
                }
                {
                    let mut gateway = state.lock().unwrap();
                    *gateway = Gateway::new(receipt);
                    if command == "watch" {
                        gateway.persist(&json!({"kind":"session", "source_session_id": SOURCE,
                            "target_session_id": TARGET, "on_events": "done", "prompt": "old"}));
                    }
                }
                let (code, stdout, stderr) = run(&args, &home).await;
                if matches!(receipt, Confirmed) {
                    assert_eq!((code, stderr.as_str()), (0, ""));
                    if include_json {
                        let response: Value = serde_json::from_str(&stdout).unwrap();
                        assert_eq!(response["wake"]["id"], 1);
                        assert_eq!(response["wake"]["target_session_id"], TARGET);
                        assert_eq!(response["wake"]["prompt"], PROMPT);
                        assert_eq!(response["wake"]["state"], "active");
                    } else {
                        for expected in ["#1", TARGET, PROMPT, "active"] {
                            assert!(stdout.contains(expected), "{stdout}");
                        }
                    }
                } else {
                    assert_eq!(
                        (code, stdout.as_str()),
                        (1, ""),
                        "{command} {receipt:?}: {stderr}"
                    );
                    if let Some(reason) = reason {
                        assert_unknown(
                            command,
                            &stderr,
                            if command == "wake" {
                                "every:30m"
                            } else {
                                "\"done\""
                            },
                        );
                        assert!(stderr.contains(reason), "{stderr}");
                    } else {
                        let (status, detail) = match receipt {
                            Rejected(status) => {
                                (&status[..3], r#"{"detail":"synthetic rejection"}"#)
                            }
                            MethodNotAllowed => ("405", "synthetic method rejection"),
                            SetupMode => ("503", "synthetic setup rejection"),
                            _ => unreachable!(),
                        };
                        assert_eq!(
                            stderr.trim_end(),
                            format!("wing {command} error: API error ({status}): {detail}")
                        );
                    }
                }
                let gateway = state.lock().unwrap();
                assert_eq!(
                    gateway.requests,
                    ["GET /api/health", "POST /api/wake/create"]
                );
                let persisted = matches!(
                    receipt,
                    CloseAfterWrite | BadBody | Truncated | Unconfirmed(_) | Confirmed
                );
                if persisted || command == "watch" {
                    assert_eq!(gateway.rows.len(), 1);
                    assert_eq!(gateway.rows[0].data["id"], 1);
                    assert_eq!(gateway.rows[0].remaining, if persisted { 3 } else { 1 });
                    assert_eq!(
                        gateway.rows[0].data["prompt"],
                        if persisted { PROMPT } else { "old" }
                    );
                } else {
                    assert!(gateway.rows.is_empty());
                }
            }
        }
    }
    std::fs::remove_dir_all(home).unwrap();
}

#[tokio::test]
async fn explicit_follow_up_can_see_finished_timer_and_new_watch() {
    let state = Arc::new(Mutex::new(Gateway::new(Receipt::CloseAfterWrite)));
    let (home, _) =
        start_fake_gateway("wing-wake-receipt", "follow-up", state.clone(), handle).await;
    let timer = ["wake", "--in", "1m", "--to", TARGET, "-p", PROMPT];
    let watch = ["watch", SOURCE, "--to", TARGET];
    for (args, context) in [(timer.as_slice(), "in:1m"), (watch.as_slice(), "done,ask")] {
        let (code, stdout, stderr) = run(args, &home).await;
        assert_eq!((code, stdout.as_str()), (1, ""));
        assert_unknown(args[0], &stderr, context);
    }
    assert_eq!(
        state.lock().unwrap().requests,
        ["GET /api/health", "POST /api/wake/create"].repeat(2)
    );

    let (code, stdout, stderr) = run(&["wake", "--list", "--json"], &home).await;
    assert_eq!((code, stderr.as_str()), (0, ""));
    let active: Vec<Value> = serde_json::from_str(&stdout).unwrap();
    assert_eq!(active.len(), 1);
    assert_eq!(active[0]["source_session_id"], SOURCE);
    assert_eq!(active[0]["on_events"], "done,ask");

    for command in ["wake", "watch"] {
        let (code, stdout, stderr) = run(&[command, "--list", "--all", "--json"], &home).await;
        assert_eq!((code, stderr.as_str()), (0, ""));
        let all: Vec<Value> = serde_json::from_str(&stdout).unwrap();
        assert_eq!(all.len(), 2);
        let finished = all.iter().find(|row| row["id"] == 1).unwrap();
        assert_eq!(finished["state"], "done");
        assert_eq!(finished["fire_count"], 1);
        assert!(all.iter().any(|row| row["id"] == 2));
    }
    assert_eq!(
        state
            .lock()
            .unwrap()
            .requests
            .iter()
            .filter(|path| *path == "GET /api/wake/list?all=true")
            .count(),
        2
    );

    state.lock().unwrap().receipt = Receipt::Confirmed;
    let (code, _, stderr) = run(&timer, &home).await;
    assert_eq!((code, stderr.as_str()), (0, ""));
    let (code, stdout, stderr) = run(&["wake", "--list", "--all", "--json"], &home).await;
    assert_eq!((code, stderr.as_str()), (0, ""));
    let all: Vec<Value> = serde_json::from_str(&stdout).unwrap();
    assert_eq!(
        all.iter()
            .filter(|row| row["kind"] == "timer")
            .map(|row| row["id"].as_i64().unwrap())
            .collect::<std::collections::BTreeSet<_>>(),
        [1, 3].into_iter().collect()
    );
    std::fs::remove_dir_all(home).unwrap();
}

#[tokio::test]
async fn default_watch_refresh_preserves_existing_options() {
    let mut gateway = Gateway::new(Receipt::CloseAfterWrite);
    gateway.persist(&json!({
        "kind": "session", "source_session_id": SOURCE, "target_session_id": TARGET,
        "prompt": PROMPT, "times": 4,
    }));
    let state = Arc::new(Mutex::new(gateway));
    let (home, _) =
        start_fake_gateway("wing-wake-receipt", "default-watch", state.clone(), handle).await;
    let (code, stdout, stderr) = run(&["watch", SOURCE, "--to", TARGET], &home).await;
    assert_eq!((code, stdout.as_str()), (1, ""));
    assert_unknown("watch", &stderr, "done,ask");
    let gateway = state.lock().unwrap();
    assert_eq!(
        gateway.requests,
        ["GET /api/health", "POST /api/wake/create"]
    );
    assert_eq!(gateway.rows.len(), 1);
    assert_eq!(gateway.rows[0].remaining, 4);
    assert_eq!(gateway.rows[0].data["prompt"], PROMPT);
    std::fs::remove_dir_all(home).unwrap();
}

#[tokio::test]
async fn list_and_cancel_failures_keep_their_own_diagnostic() {
    let state = Arc::new(Mutex::new(Gateway::new(Receipt::Confirmed)));
    state.lock().unwrap().fail_list_and_cancel = true;
    let (home, _) = start_fake_gateway("wing-wake-receipt", "list-cancel", state, handle).await;
    for command in ["wake", "watch"] {
        for flags in [&["--list"][..], &["--cancel", "1"]] {
            let mut args = vec![command];
            args.extend(flags);
            let (code, stdout, stderr) = run(&args, &home).await;
            assert_eq!((code, stdout.as_str()), (1, ""));
            assert_eq!(
                stderr.trim_end(),
                format!(
                    "wing {command} error: API error (500): {{\"detail\":\"synthetic read or cancel failure\"}}"
                )
            );
        }
    }
    std::fs::remove_dir_all(home).unwrap();
}
