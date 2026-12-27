//! Verify the dispatch receipt and wake compensation against an isolated HTTP stub.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};
use tokio::net::TcpStream;

#[allow(dead_code)]
#[path = "common/e2e.rs"]
mod e2e;
use e2e::{read_request, request_target, send_json_with_status, start_fake_gateway, wing_command};

const CHILD: &str = "20261227-130000-abcdef34";
const PARENT: &str = "synthetic-caller";
const PROMPT: &str = "synthetic-first \"quote\"\nsynthetic-second";
const WAKE: i64 = 734;
const INFO: &str = "/api/session/info?session_id=20261227-130000-abcdef34";

#[derive(Clone, Copy, Debug)]
enum SendReply {
    Disconnect {
        accepted: bool,
    },
    MissingRequestId,
    ErrorWithoutDetail,
    Error {
        status: &'static str,
        code: &'static str,
        accepted: bool,
    },
    Confirmed,
}

impl SendReply {
    fn response(self) -> Option<(&'static str, Value)> {
        match self {
            Self::Disconnect { .. } => None,
            Self::MissingRequestId => Some(("200 OK", json!({"ok": true}))),
            Self::ErrorWithoutDetail => Some((
                "500 Internal Server Error",
                json!({"error": "internal_error", "content": PROMPT}),
            )),
            Self::Error { status, code, .. } => Some((
                status,
                json!({"error": code, "detail": format!("request: {}", json!({"content": PROMPT}))}),
            )),
            Self::Confirmed => Some((
                "200 OK",
                json!({"ok": true, "request_id": "synthetic-request"}),
            )),
        }
    }

    fn accepted(self) -> bool {
        match self {
            Self::Disconnect { accepted } | Self::Error { accepted, .. } => accepted,
            Self::MissingRequestId | Self::ErrorWithoutDetail | Self::Confirmed => true,
        }
    }
}

#[derive(Clone, Copy, Debug)]
enum Notify {
    New,
    Refresh,
    Disabled,
    Answer,
}

impl Notify {
    fn registers(self) -> bool {
        matches!(self, Self::New | Self::Refresh)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Expected {
    Unknown,
    Rejected,
    Confirmed,
}

#[derive(Clone, Copy, Debug)]
struct Case {
    reply: SendReply,
    expected: Expected,
    notify: Notify,
    resume: bool,
    json: bool,
    info_available: bool,
    cancel_forbidden: bool,
}

struct Stub {
    case: Case,
    requests: Vec<(String, String, Value)>,
    accepted: bool,
    wake_active: bool,
}

async fn serve(mut stream: TcpStream, state: Arc<Mutex<Stub>>) {
    let mut buf = Vec::new();
    while let Some((head, body)) = read_request(&mut stream, &mut buf).await {
        let method = head.split_whitespace().next().unwrap();
        let target = request_target(&head);
        let body = if body.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&body).unwrap()
        };
        let response = {
            let mut stub = state.lock().unwrap();
            stub.requests.push((method.into(), target.into(), body));
            let ok = |value| Some(("200 OK", value));
            match (method, target) {
                ("GET", "/api/health") => ok(json!({
                    "service": "wing-gateway", "status": "ok", "version": "stub", "uptime": 1,
                })),
                ("POST", "/api/session/create" | "/api/session/resume") => ok(json!({
                    "session_id": CHILD, "template_name": "executor", "backend": "file",
                    "parent_session_id": PARENT,
                })),
                ("POST", "/api/wake/create") => {
                    stub.wake_active = true;
                    ok(json!({
                        "created": matches!(stub.case.notify, Notify::New),
                        "wake": {"id": WAKE, "kind": "session", "target_session_id": PARENT,
                                 "source_session_id": CHILD, "on_events": "done,ask", "state": "active"},
                    }))
                }
                ("POST", "/api/session/send") => {
                    stub.accepted = stub.case.reply.accepted();
                    stub.case.reply.response()
                }
                ("POST", "/api/wake/cancel") if stub.case.cancel_forbidden => Some((
                    "403 Forbidden",
                    json!({"error": "forbidden", "detail": "synthetic cancel rejection"}),
                )),
                ("POST", "/api/wake/cancel") => {
                    stub.wake_active = false;
                    ok(json!({"ok": true, "canceled": true}))
                }
                ("GET", INFO) if stub.case.info_available => ok(json!({
                    "model": "stub-model", "api_url": "http://stub.invalid", "tools": [],
                    "total_tokens": 0, "context_window_tokens": 128, "thinking": false, "yolo": true,
                    "context_stats": {"message_count": 0, "total_tokens": 0},
                })),
                ("GET", INFO) => Some((
                    "500 Internal Server Error",
                    json!({"error": "internal_error"}),
                )),
                _ => Some(("404 Not Found", json!({"error": "unexpected_request"}))),
            }
        };
        let Some((status, body)) = response else {
            return;
        };
        if send_json_with_status(&mut stream, status, &body.to_string())
            .await
            .is_err()
        {
            return;
        }
    }
}

struct ScratchHome(PathBuf);

impl Drop for ScratchHome {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

async fn check_case(case: Case, tag: &str) {
    let registered = case.notify.registers();
    let state = Arc::new(Mutex::new(Stub {
        case,
        requests: Vec::new(),
        accepted: false,
        wake_active: false,
    }));
    let (home, _) = start_fake_gateway("wing-run-send", tag, state.clone(), serve).await;
    let home = ScratchHome(home);
    let mut args = vec!["run", "-p", PROMPT];
    if case.resume {
        args.extend(["-r", CHILD]);
    }
    if case.json {
        args.push("--json");
    }
    match case.notify {
        Notify::Disabled => args.push("--no-notify"),
        Notify::Answer => args.extend(["--tool-call-id", "fake-ask"]),
        Notify::New | Notify::Refresh => {}
    }
    let mut command = wing_command(&args, &home.0);
    command
        .env_clear()
        .env("HOME", &home.0)
        .env("WING_HOME", &home.0)
        .env("WING_SESSION_ID", PARENT)
        .env("WING_GATEWAY_CMD", home.0.join("no-gateway-executable"))
        .current_dir(&home.0);
    if let Some(profile) = std::env::var_os("LLVM_PROFILE_FILE") {
        command.env("LLVM_PROFILE_FILE", profile);
    }
    let child = command.spawn().unwrap();
    let output = tokio::time::timeout(Duration::from_secs(5), child.wait_with_output())
        .await
        .unwrap_or_else(|_| panic!("{case:?}: CLI hung"))
        .unwrap();
    let stdout = String::from_utf8(output.stdout).unwrap();
    let stderr = String::from_utf8(output.stderr).unwrap();
    let stub = state.lock().unwrap();
    let context = format!(
        "{case:?}: status={} stdout={stdout:?} stderr={stderr:?} requests={:?}",
        output.status, stub.requests
    );
    let confirmed = case.expected == Expected::Confirmed;
    let cancels = case.expected == Expected::Rejected && matches!(case.notify, Notify::New);
    let start = if case.resume {
        "/api/session/resume"
    } else {
        "/api/session/create"
    };
    let mut expected_requests = vec![("GET", "/api/health"), ("POST", start)];
    if registered {
        expected_requests.push(("POST", "/api/wake/create"));
    }
    expected_requests.push(("POST", "/api/session/send"));
    if cancels {
        expected_requests.push(("POST", "/api/wake/cancel"));
    }
    if confirmed {
        expected_requests.push(("GET", INFO));
    }
    let requests: Vec<_> = stub
        .requests
        .iter()
        .map(|(method, target, _)| (method.as_str(), target.as_str()))
        .collect();
    assert_eq!(requests, expected_requests, "{context}");
    if case.resume {
        assert_eq!(stub.requests[1].2["session_id"], CHILD, "{context}");
    }
    if registered {
        assert_eq!(stub.requests[2].2["source_session_id"], CHILD, "{context}");
        assert_eq!(stub.requests[2].2["target_session_id"], PARENT, "{context}");
    }
    let send = &stub.requests[if registered { 3 } else { 2 }].2;
    assert_eq!(send["session_id"], CHILD, "{context}");
    assert_eq!(send["content"], PROMPT, "{context}");
    assert_eq!(
        send["tool_call_id"].as_str(),
        matches!(case.notify, Notify::Answer).then_some("fake-ask"),
        "{context}"
    );
    if cancels {
        assert_eq!(stub.requests[4].2, json!({"id": WAKE}), "{context}");
    }
    assert_eq!(stub.accepted, case.reply.accepted(), "{context}");
    assert_eq!(
        stub.wake_active,
        registered && (!cancels || case.cancel_forbidden),
        "{context}"
    );

    if confirmed {
        assert_eq!(output.status.code(), Some(0), "{context}");
        if case.json {
            let receipt: Value = serde_json::from_str(&stdout).unwrap();
            assert_eq!(receipt["session_id"], CHILD, "{context}");
            assert_eq!(receipt["notify"]["id"], WAKE, "{context}");
            assert_eq!(receipt["notify"]["on_events"], "done,ask", "{context}");
            let model = if case.info_available {
                "stub-model"
            } else {
                ""
            };
            assert_eq!(receipt["model"], model, "{context}");
        } else {
            assert!(
                stdout.contains(&format!("session_id:  {CHILD}")),
                "{context}"
            );
            assert!(
                stdout.contains(&format!("#{WAKE} → {PARENT} (on done,ask)")),
                "{context}"
            );
        }
        return;
    }

    assert_eq!(output.status.code(), Some(1), "{context}");
    assert!(stdout.is_empty(), "{context}");
    assert!(stderr.contains("Failed to send prompt"), "{context}");
    for marker in ["synthetic-first", "synthetic-second"] {
        assert!(!stderr.contains(marker), "{context}");
    }
    let reason = match case.reply {
        SendReply::Disconnect { .. } => "error sending request".into(),
        SendReply::MissingRequestId => "error decoding response body".into(),
        SendReply::ErrorWithoutDetail => "API error (500)".into(),
        SendReply::Error { status, .. } => {
            let (code, _) = status.split_once(' ').unwrap();
            format!("API error ({code})")
        }
        SendReply::Confirmed => unreachable!(),
    };
    assert!(stderr.contains(&reason), "{context}");
    if case.expected == Expected::Unknown {
        let wake_id = format!("#{WAKE}");
        assert!(stderr.contains("delivery outcome unknown"), "{context}");
        assert!(stderr.contains(CHILD), "{context}");
        assert!(stderr.contains("`wing info`"), "{context}");
        assert!(stderr.contains("`wing tail`"), "{context}");
        assert!(stderr.contains("before retrying"), "{context}");
        assert_eq!(stderr.contains(&wake_id), registered, "{context}");
        assert_eq!(
            stderr.contains("did not cancel wake"),
            registered,
            "{context}"
        );
        assert_eq!(
            stderr.contains("wing watch --list --all --json"),
            registered,
            "{context}"
        );
    } else {
        assert!(!stderr.contains("outcome unknown"), "{context}");
        if case.cancel_forbidden {
            assert!(
                stderr.contains(&format!(
                    "failed to cancel wake #{WAKE}: API error (403): forbidden"
                )),
                "{context}"
            );
        }
    }
}

#[tokio::test]
async fn dispatch_receipt_matrix() {
    use Expected::{Confirmed, Rejected, Unknown};
    use Notify::{Answer, Disabled, New, Refresh};
    use SendReply::{Disconnect, Error, MissingRequestId};

    let mut sequence = 0;
    let mut run = async |reply, expected, notify, resume, json| {
        sequence += 1;
        check_case(
            Case {
                reply,
                expected,
                notify,
                resume,
                json,
                info_available: true,
                cancel_forbidden: false,
            },
            &format!("matrix-{sequence}"),
        )
        .await;
    };
    let disconnected = Disconnect { accepted: true };
    for json in [false, true] {
        for resume in [false, true] {
            for (reply, expected, notify) in [
                (disconnected, Unknown, New),
                (Disconnect { accepted: false }, Unknown, New),
                (MissingRequestId, Unknown, New),
                (
                    Error {
                        status: "500 Internal Server Error",
                        code: "internal_error",
                        accepted: true,
                    },
                    Unknown,
                    New,
                ),
                (
                    Error {
                        status: "400 Bad Request",
                        code: "bad_request",
                        accepted: false,
                    },
                    Rejected,
                    New,
                ),
                (SendReply::Confirmed, Confirmed, New),
                (disconnected, Unknown, Disabled),
            ] {
                run(reply, expected, notify, resume, json).await;
            }
        }
        run(disconnected, Unknown, Refresh, true, json).await;
        run(disconnected, Unknown, Answer, true, json).await;
    }
    assert_eq!(sequence, 32);
}

#[tokio::test]
async fn additional_receipt_boundaries() {
    use Expected::{Confirmed, Rejected, Unknown};
    use Notify::{New, Refresh};
    use SendReply::{Error, ErrorWithoutDetail};

    let unauthorized = Error {
        status: "401 Unauthorized",
        code: "unauthorized",
        accepted: false,
    };
    let forbidden = Error {
        status: "403 Forbidden",
        code: "forbidden",
        accepted: false,
    };
    let request_timeout = Error {
        status: "408 Request Timeout",
        code: "request_timeout",
        accepted: false,
    };
    let gateway_timeout = Error {
        status: "504 Gateway Timeout",
        code: "gateway_timeout",
        accepted: true,
    };
    let setup = Error {
        status: "503 Service Unavailable",
        code: "setup_mode",
        accepted: false,
    };
    let base = Case {
        reply: SendReply::Confirmed,
        expected: Confirmed,
        notify: New,
        resume: false,
        json: true,
        info_available: false,
        cancel_forbidden: false,
    };
    for (sequence, case) in [
        base,
        Case {
            reply: request_timeout,
            expected: Unknown,
            ..base
        },
        Case {
            reply: gateway_timeout,
            expected: Unknown,
            ..base
        },
        Case {
            reply: ErrorWithoutDetail,
            expected: Unknown,
            ..base
        },
        Case {
            reply: setup,
            expected: Rejected,
            ..base
        },
        Case {
            reply: unauthorized,
            expected: Rejected,
            cancel_forbidden: true,
            ..base
        },
        Case {
            reply: forbidden,
            expected: Rejected,
            ..base
        },
        Case {
            reply: forbidden,
            expected: Rejected,
            notify: Refresh,
            resume: true,
            ..base
        },
    ]
    .into_iter()
    .enumerate()
    {
        check_case(case, &format!("boundary-{sequence}")).await;
    }
}
