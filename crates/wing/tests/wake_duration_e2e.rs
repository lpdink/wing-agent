//! Exercise local `wake` duration validation through the real CLI.

use std::sync::{Arc, Mutex};

use serde_json::{Value, json};
use tokio::io::AsyncWriteExt;
use tokio::net::TcpStream;
use wing_api_client::models::{WakeCreateResponse, WakeInfo};

#[allow(dead_code)]
#[path = "common/e2e.rs"]
mod e2e;

use e2e::{RUN_TIMEOUT, read_request, request_target, start_fake_gateway, wing_command};

const FAKE_GATEWAY_ERROR: &str = "P29_STOP";

#[derive(Debug)]
struct Request {
    method: String,
    target: String,
    body: Vec<u8>,
}

#[derive(Clone, Default)]
struct Gateway {
    requests: Arc<Mutex<Vec<Request>>>,
    success_spec: Option<String>,
}

async fn record_request(mut stream: TcpStream, gateway: Gateway) {
    let Some((head, body)) = read_request(&mut stream, &mut Vec::new()).await else {
        return;
    };
    let method = head.split_whitespace().next().unwrap();
    let target = request_target(&head);
    gateway.requests.lock().unwrap().push(Request {
        method: method.to_owned(),
        target: target.to_owned(),
        body,
    });
    let (status, payload) = match (method, target, gateway.success_spec) {
        ("GET", "/api/health", _) => (
            "200 OK",
            json!({"service": "wing-gateway", "status": "ok", "version": "test", "uptime": 1})
                .to_string(),
        ),
        ("POST", "/api/wake/create", Some(spec)) => (
            "200 OK",
            serde_json::to_string(&WakeCreateResponse {
                created: true,
                wake: WakeInfo {
                    id: 42,
                    kind: "timer".into(),
                    target_session_id: "dest".into(),
                    source_session_id: None,
                    on_events: String::new(),
                    spec: Some(spec),
                    prompt: Some("ping".into()),
                    state: "active".into(),
                    fire_count: 0,
                    last_fire_at: None,
                    last_error: None,
                    created_at: None,
                    next_fire_at: None,
                },
            })
            .unwrap(),
        ),
        _ => (
            "503 Service Unavailable",
            json!({"error": FAKE_GATEWAY_ERROR, "detail": FAKE_GATEWAY_ERROR}).to_string(),
        ),
    };
    let response = format!(
        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\
         Connection: close\r\n\r\n{payload}",
        payload.len()
    );
    let _ = stream.write_all(response.as_bytes()).await;
}

async fn wake(
    flag: &str,
    text: &str,
    json: bool,
    succeeds: bool,
) -> (std::process::Output, Vec<Request>) {
    let gateway = Gateway {
        success_spec: succeeds.then(|| format!("{}:{text}", &flag[2..])),
        ..Gateway::default()
    };
    let tag = format!("{flag}-{text}-{json}-{succeeds}");
    let (home, _) =
        start_fake_gateway("wing-wake-duration", &tag, gateway.clone(), record_request).await;
    let mut args = vec!["wake", flag, text, "-p", "ping", "--to", "dest"];
    if json {
        args.push("--json");
    }
    let output = tokio::time::timeout(
        RUN_TIMEOUT,
        wing_command(&args, &home)
            .env_clear()
            .env("HOME", &home)
            .env("WING_HOME", &home)
            .env("TMPDIR", &home)
            .current_dir(&home)
            .output(),
    )
    .await;
    std::fs::remove_dir_all(&home).unwrap();
    let output = output
        .unwrap_or_else(|_| panic!("wing {args:?} timed out"))
        .unwrap();
    let requests = std::mem::take(&mut *gateway.requests.lock().unwrap());
    (output, requests)
}

#[tokio::test]
async fn invalid_durations_fail_before_any_gateway_request() {
    for (text, diagnostic) in [
        ("1000000000000000d", "is too large"),
        ("307445734561825861m", "is too large"),
        ("5124095576030432h", "is too large"),
        ("213503982334602d", "is too large"),
        ("1h1000000000000000d", "is too large"),
        ("144115188075855872d", "is too large"),
        ("18446744073709551615s1s", "is too large"),
        ("18446744073709551616s", "invalid duration"),
    ] {
        for flag in ["--in", "--every"] {
            for json in [false, true] {
                let case = format!("{flag} {text} (json={json})");
                let (output, requests) = wake(flag, text, json, false).await;
                let stderr = String::from_utf8(output.stderr).unwrap();
                assert!(requests.is_empty(), "{case}: {requests:?}");
                assert_eq!(output.status.code(), Some(1), "{case}: {stderr}");
                assert!(output.stdout.is_empty(), "{case}: {:?}", output.stdout);
                assert!(stderr.contains("wing wake error:"), "{case}: {stderr}");
                assert!(stderr.contains(text), "{case}: {stderr}");
                assert!(stderr.contains(diagnostic), "{case}: {stderr}");
                assert!(!stderr.contains("panicked"), "{case}: {stderr}");
                assert!(!stderr.contains(FAKE_GATEWAY_ERROR), "{case}: {stderr}");
            }
        }
    }
}

#[tokio::test]
async fn valid_durations_send_the_original_spec_once() {
    for (flag, schedule) in [("--in", "in"), ("--every", "every")] {
        for json in [false, true] {
            for (text, succeeds) in [("1h30m", false), ("1h30m", true), ("90m", true)] {
                let spec = format!("{schedule}:{text}");
                let (output, requests) = wake(flag, text, json, succeeds).await;
                let case = format!("{flag} {text} (json={json}, success={succeeds})");
                let stdout = String::from_utf8(output.stdout).unwrap();
                let stderr = String::from_utf8(output.stderr).unwrap();
                let routes: Vec<_> = requests
                    .iter()
                    .map(|request| (request.method.as_str(), request.target.as_str()))
                    .collect();
                assert_eq!(
                    routes,
                    [("GET", "/api/health"), ("POST", "/api/wake/create")],
                    "{case}: {stderr}"
                );
                let body: Value = serde_json::from_slice(&requests[1].body).unwrap();
                assert_eq!(body["target_session_id"], "dest", "{case}: {body}");
                assert_eq!(body["prompt"], "ping", "{case}: {body}");
                assert_eq!(body["spec"], spec, "{case}: {body}");
                if succeeds {
                    assert_eq!(output.status.code(), Some(0), "{case}: {stderr}");
                    assert!(stderr.is_empty(), "{case}: {stderr}");
                    if json {
                        let output: Value = serde_json::from_str(&stdout).unwrap();
                        assert_eq!(output["wake"]["id"], 42);
                        assert_eq!(output["wake"]["target_session_id"], "dest");
                    } else {
                        assert!(
                            stdout.lines().any(|line| line == "wake:    #42"),
                            "{case}: {stdout}"
                        );
                        assert!(
                            stdout.lines().any(|line| line == "target:  dest"),
                            "{case}: {stdout}"
                        );
                    }
                } else {
                    assert_eq!(output.status.code(), Some(1), "{case}: {stderr}");
                    assert!(stdout.is_empty(), "{case}: {stdout}");
                    assert!(stderr.contains("API error (503)"), "{case}: {stderr}");
                    assert!(stderr.contains(FAKE_GATEWAY_ERROR), "{case}: {stderr}");
                }
            }
        }
    }
}
