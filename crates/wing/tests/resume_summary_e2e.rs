//! `wing resume` receipts from a real CLI process and a loopback fake gateway.

#[allow(dead_code)]
#[path = "common/e2e.rs"]
mod e2e;

use std::process::Stdio;
use std::sync::{Arc, Mutex};

use e2e::{
    RUN_TIMEOUT, read_request, request_target, send_json_with_status, start_fake_gateway,
    wing_command,
};
use serde_json::{Value, json};
use tokio::net::TcpStream;

const SESSION_ID: &str = "s-test";
const INFO_TARGET: &str = "/api/session/info?session_id=s-test";
const ERROR_DETAIL: &str = "synthetic gateway error body";

#[derive(Clone)]
struct Stub {
    info: Option<(&'static str, Value)>,
    requests: Arc<Mutex<Vec<Request>>>,
}

struct Request {
    line: String,
    body: Vec<u8>,
}

async fn handle_conn(mut stream: TcpStream, stub: Stub) {
    let mut buffer = Vec::new();
    while let Some((head, body)) = read_request(&mut stream, &mut buffer).await {
        let method = head.split_whitespace().next().unwrap_or_default();
        let target = request_target(&head);
        stub.requests.lock().unwrap().push(Request {
            line: format!("{method} {target}"),
            body,
        });
        let (status, response) = match (method, target) {
            ("GET", "/api/health") => (
                "200 OK",
                json!({"service": "wing-gateway", "status": "ok", "version": "test", "uptime": 1}),
            ),
            ("POST", "/api/session/resume") if stub.info.is_some() => (
                "200 OK",
                json!({"session_id": SESSION_ID, "template_name": "executor", "workspace": "/tmp/stub-ws"}),
            ),
            ("GET", INFO_TARGET) => stub
                .info
                .clone()
                .unwrap_or(("404 Not Found", json!({"error": "not_found"}))),
            _ => ("404 Not Found", json!({"error": "not_found"})),
        };
        if send_json_with_status(&mut stream, status, &response.to_string())
            .await
            .is_err()
        {
            break;
        }
    }
}

async fn run_resume(
    case: &str,
    info: Option<(&'static str, Value)>,
    json_mode: bool,
    stderr: Stdio,
) -> (i32, String, String) {
    let restored = info.is_some();
    let stub = Stub {
        info,
        requests: Arc::default(),
    };
    let tag = format!("{case}-{json_mode}");
    let (home, _) =
        start_fake_gateway("wing-resume-summary", &tag, stub.clone(), handle_conn).await;
    let mut args = vec!["resume", SESSION_ID];
    if json_mode {
        args.push("--json");
    }
    let home_str = home.to_str().unwrap();
    let env = [
        ("HOME", home_str),
        ("XDG_CONFIG_HOME", home_str),
        ("XDG_DATA_HOME", home_str),
        ("NO_PROXY", "127.0.0.1"),
        ("no_proxy", "127.0.0.1"),
    ];
    let child = wing_command(&args, &home)
        .envs(env)
        .stderr(stderr)
        .spawn()
        .unwrap();
    let output = tokio::time::timeout(RUN_TIMEOUT, child.wait_with_output())
        .await
        .expect("resume timed out")
        .unwrap();
    std::fs::remove_dir_all(home).unwrap();

    let requests = stub.requests.lock().unwrap();
    let actual = requests
        .iter()
        .map(|request| request.line.as_str())
        .collect::<Vec<_>>();
    let mut expected = vec!["GET /api/health", "POST /api/session/resume"];
    let info_request = format!("GET {INFO_TARGET}");
    if restored {
        expected.push(&info_request);
    }
    assert_eq!(actual, expected, "{case} {args:?}: {output:?}");
    assert_eq!(
        serde_json::from_slice::<Value>(&requests[1].body).unwrap(),
        json!({"session_id": SESSION_ID})
    );
    (
        output.status.code().unwrap_or(-1),
        String::from_utf8(output.stdout).unwrap(),
        String::from_utf8(output.stderr).unwrap(),
    )
}

fn session_info(status: Option<&str>, messages: i64, tokens: i64) -> Value {
    let mut info = json!({
        "model": "model-test",
        "model_id": "m",
        "api_url": "http://stub",
        "tools": [],
        "total_tokens": 0,
        "context_window_tokens": 128000,
        "thinking": false,
        "yolo": false,
        "context_stats": {"message_count": messages, "total_tokens": tokens},
    });
    if let Some(status) = status {
        info["status"] = json!(status);
    }
    info
}

fn assert_summary(stdout: &str, json_mode: bool, status: Option<&str>, counts: Option<(i64, i64)>) {
    let (model, model_id) = if counts.is_some() {
        ("model-test", Some("m"))
    } else {
        ("", None)
    };
    if json_mode {
        // Compare the full object so missing keys cannot pass as null values.
        assert_eq!(
            serde_json::from_str::<Value>(stdout).unwrap(),
            json!({
                "session_id": SESSION_ID,
                "template_name": "executor",
                "workspace": "/tmp/stub-ws",
                "status": status.unwrap_or_default(),
                "model": model,
                "model_id": model_id,
                "message_count": counts.map(|(messages, _)| messages),
                "total_tokens": counts.map(|(_, tokens)| tokens),
            })
        );
    } else {
        let status_line =
            status.map_or_else(String::new, |status| format!("status:      {status}\n"));
        let model = model_id.map_or_else(|| "-".into(), |id| format!("{model} ({id})"));
        let (messages, tokens) = counts.map_or_else(
            || ("unknown".into(), "unknown".into()),
            |(messages, tokens)| (messages.to_string(), tokens.to_string()),
        );
        assert_eq!(
            stdout,
            format!(
                "session_id:  {SESSION_ID}\n{status_line}model:       {model}\ntemplate:    executor\n\
             workspace:   /tmp/stub-ws\nmessages:    {messages}\ntokens:      {tokens}\n"
            )
        );
    }
}

#[tokio::test]
async fn failed_info_warns_and_keeps_the_successful_resume_receipt() {
    for (case, status, body, reason) in [
        (
            "http-error",
            "503 Service Unavailable",
            json!({"detail": ERROR_DETAIL}),
            "HTTP 503",
        ),
        (
            "decode-error",
            "200 OK",
            json!({}),
            "unreadable gateway response",
        ),
    ] {
        for json_mode in [false, true] {
            let (code, stdout, stderr) = run_resume(
                case,
                Some((status, body.clone())),
                json_mode,
                Stdio::piped(),
            )
            .await;
            assert_eq!(code, 0, "{stderr}");
            assert_summary(&stdout, json_mode, None, None);
            assert_eq!(stderr.lines().count(), 1, "{stderr}");
            assert!(
                stderr.contains("session restored, but summary unavailable"),
                "{stderr}"
            );
            assert!(stderr.contains(reason), "{stderr}");
            assert!(stderr.contains("wing info <SID>"), "{stderr}");
            assert!(!stderr.contains(ERROR_DETAIL), "{stderr}");
        }
    }
}

#[cfg(unix)]
#[tokio::test]
async fn a_closed_stderr_does_not_interrupt_the_successful_receipt() {
    let (code, stdout, _) = run_resume(
        "closed-stderr",
        Some(("503 Service Unavailable", json!({"detail": ERROR_DETAIL}))),
        true,
        e2e::closed_stdout(),
    )
    .await;
    assert_eq!(code, 0);
    assert_summary(&stdout, true, None, None);
}

#[tokio::test]
async fn known_counts_are_integers_even_for_zero_or_missing_status() {
    for (case, status, messages, tokens) in [
        ("nonzero", Some("idle"), 4, 1234),
        ("zero", Some("idle"), 0, 0),
        ("missing-status", None, 4, 1234),
    ] {
        let info = session_info(status, messages, tokens);
        for json_mode in [false, true] {
            let (code, stdout, stderr) = run_resume(
                case,
                Some(("200 OK", info.clone())),
                json_mode,
                Stdio::piped(),
            )
            .await;
            assert_eq!(code, 0, "{stderr}");
            assert!(stderr.is_empty(), "{stderr}");
            assert_summary(&stdout, json_mode, status, Some((messages, tokens)));
        }
    }
}

#[tokio::test]
async fn failed_resume_exits_before_fetching_info() {
    for json_mode in [false, true] {
        let (code, stdout, stderr) =
            run_resume("resume-error", None, json_mode, Stdio::piped()).await;
        assert_eq!(code, 1, "{stderr}");
        assert!(stdout.is_empty(), "{stdout}");
        assert!(stderr.contains("session s-test not found"), "{stderr}");
    }
}
