//! Exercise custom wake prompts across argv, HTTP registration, and CLI receipts.

#[allow(dead_code)]
#[path = "common/e2e.rs"]
mod e2e;

use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use e2e::{read_request, request_path, send_json, start_fake_gateway, wing_command};
use serde_json::{Value, json};
use tokio::net::TcpStream;

const HEALTH: &str = "/api/health";
const CREATE: &str = "/api/session/create";
const RESUME: &str = "/api/session/resume";
const WAKE: &str = "/api/wake/create";
const SEND: &str = "/api/session/send";
const INFO: &str = "/api/session/info";
const OLD_PROMPT: &str = "old";
const INPUTS: [Option<&str>; 12] = [
    Some(" /demo item"),
    Some("/demo item"),
    Some("    if ready:\n        next_step()\n"),
    Some("\talpha\r\n\tbeta\r\n"),
    Some("\u{3000}复核\u{a0}"),
    Some("end  "),
    Some("\n\nstart"),
    Some("a  b\n  c"),
    Some(""),
    Some(" \t\r\n\u{3000}"),
    None,
    Some("  stage: one\n  next: two\n"),
];

#[derive(Debug, Clone, Copy)]
enum Entry {
    Watch,
    Run,
    Resume,
}

impl Entry {
    fn args(self) -> Vec<&'static str> {
        match self {
            Self::Watch => vec![
                "watch", "child", "--to", "parent", "--on", "ask,done", "--times", "3",
            ],
            Self::Run => vec![
                "run",
                "-p",
                "task",
                "--notify-to",
                "parent",
                "--notify-on",
                "ask,done",
            ],
            Self::Resume => vec![
                "run",
                "-r",
                "child",
                "-p",
                "task",
                "--notify-to",
                "parent",
                "--notify-on",
                "ask,done",
            ],
        }
    }

    fn paths(self) -> &'static [&'static str] {
        match self {
            Self::Watch => &[HEALTH, WAKE],
            Self::Run => &[HEALTH, CREATE, WAKE, SEND, INFO],
            Self::Resume => &[HEALTH, RESUME, WAKE, SEND, INFO],
        }
    }
}

#[derive(Debug)]
struct Request {
    method: String,
    path: String,
    body: Value,
}

#[derive(Clone)]
struct Gateway {
    requests: Arc<Mutex<Vec<Request>>>,
    refresh: bool,
}

impl Gateway {
    fn reply(&self, request: &Request) -> Value {
        match (request.method.as_str(), request.path.as_str()) {
            ("GET", HEALTH) => {
                json!({"service": "wing-gateway", "status": "ok", "version": "test", "uptime": 1})
            }
            ("POST", CREATE | RESUME) => {
                json!({"session_id": "child", "template_name": "default", "backend": "file"})
            }
            ("POST", SEND) => json!({"ok": true, "request_id": "task-request"}),
            ("GET", INFO) => json!({
                "model": "stub", "api_url": "http://stub", "tools": [], "status": "idle",
                "total_tokens": 0, "context_window_tokens": 128000, "thinking": false, "yolo": false,
                "context_stats": {"message_count": 0, "total_tokens": 0},
            }),
            ("POST", WAKE) => {
                let body = &request.body;
                let prompt = body
                    .get("prompt")
                    .and_then(Value::as_str)
                    .or(self.refresh.then_some(OLD_PROMPT));
                json!({
                    "created": !self.refresh,
                    "wake": {
                        "id": 7, "kind": "session", "state": "active", "fire_count": 0,
                        "created_at": "2026-10-10T12:00:00",
                        "target_session_id": body["target_session_id"],
                        "source_session_id": body["source_session_id"],
                        "on_events": body["on_events"], "prompt": prompt,
                    },
                })
            }
            _ => panic!("unexpected request: {request:?}"),
        }
    }

    async fn serve(self, mut stream: TcpStream) {
        let mut buffer = Vec::new();
        while let Some((head, bytes)) = read_request(&mut stream, &mut buffer).await {
            let request = Request {
                method: head.split_whitespace().next().unwrap().into(),
                path: request_path(&head).into(),
                body: if bytes.is_empty() {
                    Value::Null
                } else {
                    serde_json::from_slice(&bytes).unwrap()
                },
            };
            let reply = self.reply(&request);
            self.requests.lock().unwrap().push(request);
            send_json(&mut stream, &reply.to_string()).await.unwrap();
        }
    }
}

struct Home(PathBuf);

impl Drop for Home {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

async fn invoke(tag: &str, refresh: bool, args: &[&str], paths: &[&str]) -> (String, Vec<Request>) {
    let gateway = Gateway {
        requests: Arc::default(),
        refresh,
    };
    let (home, _) = start_fake_gateway(
        "wing-session-wake-prompt",
        tag,
        gateway.clone(),
        |stream, gateway| gateway.serve(stream),
    )
    .await;
    let home = Home(home);
    let output = tokio::time::timeout(
        Duration::from_secs(5),
        wing_command(args, &home.0)
            .env_clear()
            .env("WING_HOME", &home.0)
            .env("HOME", &home.0)
            .env("USERPROFILE", &home.0)
            .env("WING_GATEWAY_CMD", home.0.join("no-gateway"))
            .current_dir(&home.0)
            .output(),
    )
    .await
    .expect("CLI timed out")
    .unwrap();
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert_eq!(output.status.code(), Some(0), "{tag}: {stderr}");
    assert!(stderr.is_empty(), "{tag}: {stderr}");
    let requests = std::mem::take(&mut *gateway.requests.lock().unwrap());
    let actual: Vec<_> = requests
        .iter()
        .map(|request| request.path.as_str())
        .collect();
    assert_eq!(actual, paths, "{tag}");
    if let Some(send) = requests.iter().find(|request| request.path == SEND) {
        assert_eq!(send.body["session_id"], "child", "{tag}");
        assert_eq!(send.body["content"], "task", "{tag}");
    }
    (String::from_utf8(output.stdout).unwrap(), requests)
}

fn wake_body(requests: &[Request]) -> &Value {
    &requests
        .iter()
        .find(|request| request.path == WAKE)
        .unwrap()
        .body
}

#[tokio::test]
async fn json_receipts_preserve_session_wake_prompts() {
    let mut changed = Vec::new();
    let mut request_count = 0;
    for (entry, refresh) in [
        (Entry::Watch, false),
        (Entry::Watch, true),
        (Entry::Run, false),
        (Entry::Resume, true),
    ] {
        for (index, input) in INPUTS.into_iter().enumerate() {
            let mut args = entry.args();
            args.push("--json");
            let flag = match entry {
                Entry::Watch if index % 2 == 0 => "-p",
                Entry::Watch => "--prompt",
                Entry::Run | Entry::Resume => "--notify-prompt",
            };
            let combined;
            if let Some(text) = input {
                if index % 3 == 1 {
                    combined = format!("{flag}={text}");
                    args.push(&combined);
                } else {
                    args.extend([flag, text]);
                }
            }
            let tag = format!("{entry:?}-{refresh}-{index}");
            let (stdout, requests) = invoke(&tag, refresh, &args, entry.paths()).await;
            request_count += requests.len();
            let wake = wake_body(&requests);
            let expected = match index {
                8..=10 => None,
                _ => input.map(Value::from),
            };
            let mut fields = json!({
                "kind": "session", "source_session_id": "child", "target_session_id": "parent",
                "on_events": "done,ask",
            });
            if matches!(entry, Entry::Watch) {
                fields["times"] = json!(3);
            }
            if let Some(prompt) = wake.get("prompt") {
                fields["prompt"] = prompt.clone();
            }
            assert_eq!(*wake, fields, "{tag}");
            if wake.get("prompt") != expected.as_ref() {
                changed.push(format!(
                    "{tag}: expected {expected:?}, got {:?}",
                    wake.get("prompt")
                ));
            }

            let output: Value = serde_json::from_str(&stdout).unwrap();
            let receipt = if matches!(entry, Entry::Watch) {
                &output["wake"]
            } else {
                assert_eq!(output["model"], "stub", "{tag}");
                assert_eq!(output["prompt"], "task", "{tag}");
                &output["notify"]
            };
            assert_eq!(receipt["id"], 7, "{tag}");
            assert_eq!(receipt["target_session_id"], "parent", "{tag}");
            assert_eq!(receipt["on_events"], "done,ask", "{tag}");
            let stored = wake
                .get("prompt")
                .and_then(Value::as_str)
                .or(refresh.then_some(OLD_PROMPT));
            let receipt_prompt = match (entry, stored) {
                (_, Some(prompt)) => Some(json!(prompt)),
                (Entry::Watch, None) => Some(Value::Null),
                (Entry::Run | Entry::Resume, None) => None,
            };
            assert_eq!(receipt.get("prompt"), receipt_prompt.as_ref(), "{tag}");
        }
    }
    assert_eq!(request_count, 168);
    assert!(
        changed.is_empty(),
        "{} changed wake prompts:\n{}",
        changed.len(),
        changed.join("\n")
    );
}

#[tokio::test]
async fn text_receipts_and_disabled_notify_preserve_dispatch_behavior() {
    let input = "\n  stage: one\n  next: two  \n";
    for (entry, flag, receipt) in [
        (Entry::Watch, "-p", "wake:    #7"),
        (
            Entry::Run,
            "--notify-prompt",
            "notify:      #7 → parent (on done,ask)",
        ),
    ] {
        let mut args = entry.args();
        args.extend([flag, input]);
        let (stdout, requests) =
            invoke(&format!("text-{entry:?}"), false, &args, entry.paths()).await;
        assert!(stdout.lines().any(|line| line == receipt), "{stdout}");
        assert_eq!(wake_body(&requests)["prompt"], input);
        if matches!(entry, Entry::Watch) {
            assert!(
                stdout
                    .lines()
                    .any(|line| line == "prompt:     stage: one   next: two   "),
                "{stdout}"
            );
        }
    }

    let mut args = Entry::Run.args();
    args.extend(["--notify-prompt", input, "--no-notify"]);
    let (stdout, _) = invoke("disabled", false, &args, &[HEALTH, CREATE, SEND, INFO]).await;
    assert!(
        stdout
            .lines()
            .any(|line| line == "notify:      off (--no-notify)"),
        "{stdout}"
    );
}
