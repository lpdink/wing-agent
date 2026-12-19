//! Run the actual memory CLI against a loopback gateway using Python wire fixtures.

use std::path::PathBuf;
use std::process::Stdio;
use std::sync::{Arc, LazyLock, Mutex};

use serde_json::Value;
use tokio::io::AsyncWriteExt;
use tokio::net::TcpStream;

mod common;

use common::e2e::{
    RUN_TIMEOUT, read_request, run_wing, run_wing_with_env, start_fake_gateway, wing_command,
};

static WIRE: LazyLock<Value> = LazyLock::new(|| {
    serde_json::from_str(include_str!(
        "../../wing-api-client/tests/fixtures/memory_wire.json"
    ))
    .unwrap()
});

#[derive(Debug)]
struct Request {
    line: String,
    authenticated: bool,
    body: Value,
}

#[derive(Default)]
struct Stub {
    home: PathBuf,
    requests: Arc<Mutex<Vec<Request>>>,
}

impl Stub {
    async fn start(tag: &str) -> Self {
        let mut stub = Self::default();
        (stub.home, _) =
            start_fake_gateway("wing-memory", tag, stub.requests.clone(), handle).await;
        std::fs::create_dir_all(stub.home.join("tui")).unwrap();
        std::fs::write(stub.home.join("tui/config.yaml"), "api_key: fixture-key\n").unwrap();
        stub
    }

    fn assert_requests(&self, expected: &[(&str, &Value)]) {
        let requests = self.requests.lock().unwrap();
        assert_eq!(requests.len(), expected.len(), "{requests:?}");
        for (request, (route, body)) in requests.iter().zip(expected) {
            assert_eq!(request.line, format!("POST /api/memory/{route} HTTP/1.1"));
            assert!(request.authenticated);
            assert_eq!(&request.body, *body);
        }
    }
}

impl Drop for Stub {
    fn drop(&mut self) {
        if !self.home.as_os_str().is_empty() {
            let _ = std::fs::remove_dir_all(&self.home);
        }
    }
}

async fn handle(mut stream: TcpStream, requests: Arc<Mutex<Vec<Request>>>) {
    let Some((head, raw)) = read_request(&mut stream, &mut Vec::new()).await else {
        return;
    };
    let line = head.lines().next().unwrap().to_string();
    let authenticated = head
        .lines()
        .any(|header| header.eq_ignore_ascii_case("authorization: Bearer fixture-key"));
    let body: Value = serde_json::from_slice(&raw).unwrap_or(Value::Null);
    let (status, key) = match line.split_whitespace().nth(1) {
        Some("/api/memory/save") => match body["summary"].as_str() {
            Some("timeout") => ("504 Gateway Timeout", "timed_out"),
            Some("disconnect") => ("", ""),
            Some("redirect") => ("307 Temporary Redirect", "not_found"),
            _ if body.get("origin").is_some() => ("200 OK", "saved_agent"),
            _ => ("200 OK", "saved_human"),
        },
        Some("/api/memory/query") => match (body["id"].as_str(), body["text"].as_str()) {
            (Some("m_trace"), _) => ("200 OK", "trace_detail"),
            (Some("m_example"), _) => ("200 OK", "explicit_detail"),
            (Some(_), _) => ("404 Not Found", "not_found"),
            (_, Some("归档")) => ("200 OK", "search_results"),
            _ => ("200 OK", "empty_results"),
        },
        _ => ("404 Not Found", "not_found"),
    };
    requests.lock().unwrap().push(Request {
        line,
        authenticated,
        body,
    });
    if status.is_empty() {
        return;
    }
    let response = WIRE[key].to_string();
    let location = if status.starts_with("307") {
        "Location: /replay\r\n"
    } else {
        ""
    };
    stream
        .write_all(
            format!(
                "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nConnection: close\r\n\
                 {location}Content-Length: {}\r\n\r\n{response}",
                response.len()
            )
            .as_bytes(),
        )
        .await
        .unwrap();
}

fn assert_json(stdout: &str, expected: &str) {
    assert_eq!(
        serde_json::from_str::<Value>(stdout).unwrap(),
        WIRE[expected]
    );
}

#[tokio::test]
async fn saves_exact_stdin_and_attributes_only_agent_saves() {
    let stub = Stub::start("save").await;
    let input = &WIRE["save_agent"];
    let summary = input["summary"].as_str().unwrap();
    let content = input["content"].as_str().unwrap();
    let origin = &input["origin"];
    let session = origin["session_id"].as_str().unwrap();
    let model = origin["model_name"].as_str().unwrap();
    let workspace = origin["workspace"].as_str().unwrap();

    let env = [
        ("WING_SESSION_ID", ""),
        ("WING_MODEL_NAME", model),
        ("WING_WORKSPACE", workspace),
    ];
    let args = ["memory", "save", "--summary", summary, "--content", content];
    let (code, stdout, stderr) = run_wing_with_env(&args, &stub.home, &env).await;
    assert_eq!(code, 0, "{stderr}");
    assert!(stdout.contains("Saved [m_example] explicit · 2026-01-02T03:04:05.123456"));

    let mut child = wing_command(
        &[
            "memory",
            "save",
            "--summary",
            summary,
            "--content",
            "-",
            "--json",
        ],
        &stub.home,
    )
    .env("WING_SESSION_ID", session)
    .env("WING_MODEL_NAME", model)
    .env("WING_WORKSPACE", workspace)
    .stdin(Stdio::piped())
    .spawn()
    .unwrap();
    let output = tokio::time::timeout(RUN_TIMEOUT, async {
        child
            .stdin
            .take()
            .unwrap()
            .write_all(content.as_bytes())
            .await
            .unwrap();
        child.wait_with_output().await.unwrap()
    })
    .await
    .unwrap();
    assert!(output.status.success(), "{:?}", output.stderr);
    assert_json(std::str::from_utf8(&output.stdout).unwrap(), "saved_agent");

    let env = [
        ("WING_SESSION_ID", session),
        ("WING_MODEL_NAME", model),
        ("WING_WORKSPACE", ""),
    ];
    let (code, stdout, stderr) = run_wing_with_env(&args, &stub.home, &env).await;
    assert_eq!(code, 0, "{stderr}");
    assert!(stdout.contains(session));
    assert!(!stdout.contains(model));
    assert!(!stdout.contains(workspace));
    stub.assert_requests(&[
        ("save", &WIRE["save_human"]),
        ("save", &WIRE["save_agent"]),
        ("save", &WIRE["save_agent_without_workspace"]),
    ]);
}

#[tokio::test]
async fn query_distinguishes_search_detail_empty_results_and_warnings() {
    let stub = Stub::start("query").await;
    let (code, stdout, stderr) = run_wing(&["memory", "query", "归档"], &stub.home).await;
    assert_eq!(code, 0, "{stderr}");
    assert!(stdout.contains("3 result(s)"));
    assert!(stdout.contains("wing memory query --id <ID>"));
    assert!(stdout.contains("[m_trace] trace · 2026-01-02T04:05:06.789012"));
    assert!(!stdout.contains("Preserve indentation"));

    let (code, stdout, stderr) = run_wing(
        &["memory", "query", "归档", "--limit", "3", "--json"],
        &stub.home,
    )
    .await;
    assert_eq!(code, 0, "{stderr}");
    assert_json(&stdout, "search_results");

    let args = ["memory", "query", "--id", "m_trace"];
    let (code, stdout, stderr) = run_wing(&args, &stub.home).await;
    assert_eq!(code, 0, "{stderr}");
    assert!(stdout.starts_with("Warning: History indexing is still catching up.\n"));
    assert!(stdout.contains("c0de0000000000000000000000000029\nBash · failed\n$ gzip -t"));
    let (code, stdout, stderr) = run_wing(
        &["memory", "query", "--id", "m_trace", "--json"],
        &stub.home,
    )
    .await;
    assert_eq!(code, 0, "{stderr}");
    assert_json(&stdout, "trace_detail");

    let (code, stdout, stderr) =
        run_wing(&["memory", "query", "--id", "m_example"], &stub.home).await;
    assert_eq!(code, 0, "{stderr}");
    assert!(stdout.contains(
        "归档优先读 history.jsonl\nRead the plain history first.\n    Preserve indentation.\n"
    ));

    let (code, stdout, stderr) = run_wing(
        &["memory", "query", "--json", "--", "--session-id"],
        &stub.home,
    )
    .await;
    assert_eq!(code, 0, "{stderr}");
    assert_json(&stdout, "empty_results");
    let (code, stdout, stderr) = run_wing(&["memory", "query", "no-hits"], &stub.home).await;
    assert_eq!(code, 0, "{stderr}");
    assert!(stdout.starts_with("No matching memories."));

    stub.assert_requests(&[
        ("query", &WIRE["query_text"]),
        ("query", &WIRE["query_text_with_limit"]),
        ("query", &WIRE["query_id"]),
        ("query", &WIRE["query_id"]),
        ("query", &serde_json::json!({"id": "m_example"})),
        ("query", &serde_json::json!({"text": "--session-id"})),
        ("query", &serde_json::json!({"text": "no-hits"})),
    ]);
}

#[tokio::test]
async fn rejects_bad_arguments_and_incomplete_origin_before_http() {
    let stub = Stub::start("bad-input").await;
    for args in [
        &["memory", "query"][..],
        &["memory", "query", "text", "--id", "m_trace"],
        &["memory", "query", "text", "--limit", "0"],
        &["memory", "query", "text", "--limit", "11"],
        &["memory", "save", "--summary", "note"],
    ] {
        let (code, stdout, stderr) = run_wing(args, &stub.home).await;
        assert_eq!(code, 2, "{args:?}: {stderr}");
        assert!(stdout.is_empty());
    }
    let args = ["memory", "save", "--summary", "note", "--content", "text"];
    for (session, model, diagnostic) in [
        ("../invalid", "model", "WING_SESSION_ID"),
        ("my-session", "", "WING_MODEL_NAME"),
    ] {
        let env = [("WING_SESSION_ID", session), ("WING_MODEL_NAME", model)];
        let (code, stdout, stderr) = run_wing_with_env(&args, &stub.home, &env).await;
        assert_eq!(code, 1, "{stderr}");
        assert!(stdout.is_empty());
        assert!(stderr.contains(diagnostic), "{stderr}");
    }
    stub.assert_requests(&[]);
}

#[tokio::test]
async fn malformed_stdin_fails_before_http() {
    let stub = Stub::start("bad-stdin").await;
    let mut child = wing_command(
        &["memory", "save", "--summary", "note", "--content", "-"],
        &stub.home,
    )
    .stdin(Stdio::piped())
    .spawn()
    .unwrap();
    let output = tokio::time::timeout(RUN_TIMEOUT, async {
        child
            .stdin
            .take()
            .unwrap()
            .write_all(&[0xff])
            .await
            .unwrap();
        child.wait_with_output().await.unwrap()
    })
    .await
    .unwrap();
    assert_eq!(output.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&output.stderr).contains("stdin content must be valid UTF-8"));
    stub.assert_requests(&[]);
}

#[tokio::test]
async fn rejected_queries_and_ambiguous_saves_fail_without_replay() {
    let stub = Stub::start("errors").await;
    let (code, stdout, stderr) = run_wing(
        &["memory", "query", "--id", "missing", "--json"],
        &stub.home,
    )
    .await;
    assert_eq!(code, 1);
    assert!(stdout.is_empty());
    assert!(stderr.contains("API error (404): Memory not found"));

    for summary in ["timeout", "disconnect", "redirect"] {
        let (code, stdout, stderr) = run_wing(
            &[
                "memory",
                "save",
                "--summary",
                summary,
                "--content",
                "text",
                "--json",
            ],
            &stub.home,
        )
        .await;
        assert_eq!(code, 1, "{summary}: {stderr}");
        assert!(stdout.is_empty());
        if summary == "redirect" {
            assert!(stderr.contains("API error (307)"), "{stderr}");
        } else {
            assert!(
                stderr.contains("Search by keyword before retrying"),
                "{stderr}"
            );
        }
    }
    stub.assert_requests(&[
        ("query", &serde_json::json!({"id": "missing"})),
        (
            "save",
            &serde_json::json!({"summary": "timeout", "content": "text"}),
        ),
        (
            "save",
            &serde_json::json!({"summary": "disconnect", "content": "text"}),
        ),
        (
            "save",
            &serde_json::json!({"summary": "redirect", "content": "text"}),
        ),
    ]);
}
