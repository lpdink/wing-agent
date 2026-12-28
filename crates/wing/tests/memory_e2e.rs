//! Run the memory CLI against a loopback test server using Go gateway HTTP fixtures.

use std::path::PathBuf;
use std::process::Stdio;
use std::sync::{Arc, LazyLock, Mutex};

use serde_json::{Value, json};
use tokio::io::AsyncWriteExt;
use tokio::net::TcpStream;

mod common;

use common::e2e::{
    RUN_TIMEOUT, header_value, read_request, run_wing, run_wing_with_env, start_fake_gateway,
    wing_command,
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

struct Reply {
    status: &'static str,
    body: Value,
}

impl Reply {
    fn fixture(status: &'static str, key: &str) -> Self {
        Self {
            status,
            body: WIRE.get(key).unwrap().clone(),
        }
    }

    fn ok(key: &str) -> Self {
        Self::fixture("200 OK", key)
    }

    fn created(key: &str) -> Self {
        Self::fixture("201 Created", key)
    }
}

struct Stub {
    home: PathBuf,
    requests: Arc<Mutex<Vec<Request>>>,
}

impl Stub {
    async fn start(tag: &str, replies: Vec<Reply>) -> Self {
        let requests = Arc::new(Mutex::new(Vec::new()));
        let (home, _) = start_fake_gateway(
            "wing-memory",
            tag,
            (requests.clone(), Arc::new(replies)),
            handle,
        )
        .await;
        std::fs::create_dir_all(home.join("tui")).unwrap();
        std::fs::write(home.join("tui/config.yaml"), "api_key: fixture-key\n").unwrap();
        Self { home, requests }
    }

    fn assert_requests(&self, expected: &[(&str, &Value)]) {
        let requests = self.requests.lock().unwrap();
        assert_eq!(requests.len(), expected.len(), "{requests:?}");
        for (request, (line, body)) in requests.iter().zip(expected) {
            assert_eq!(request.line, format!("{line} HTTP/1.1"));
            assert!(request.authenticated);
            assert_eq!(&request.body, *body);
        }
    }
}

impl Drop for Stub {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.home);
    }
}

type GatewayState = (Arc<Mutex<Vec<Request>>>, Arc<Vec<Reply>>);

async fn handle(mut stream: TcpStream, (requests, replies): GatewayState) {
    let Some((head, raw)) = read_request(&mut stream, &mut Vec::new()).await else {
        return;
    };
    let index = {
        let mut log = requests.lock().unwrap();
        let index = log.len();
        log.push(Request {
            line: head.lines().next().unwrap().to_owned(),
            authenticated: header_value(&head, "authorization") == Some("Bearer fixture-key"),
            body: if raw.is_empty() {
                Value::Null
            } else {
                serde_json::from_slice(&raw).unwrap()
            },
        });
        index
    };
    let unexpected = Reply::fixture("404 Not Found", "not_found");
    let reply = replies.get(index).unwrap_or(&unexpected);
    if reply.status.is_empty() {
        return;
    }
    let response = reply.body.to_string();
    let location = if reply.status.starts_with('3') {
        "Location: /replay\r\n"
    } else {
        ""
    };
    stream
        .write_all(
            format!(
                "HTTP/1.1 {}\r\nContent-Type: application/json\r\nConnection: close\r\n\
                 {location}Content-Length: {}\r\n\r\n{response}",
                reply.status,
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

async fn run_with_stdin(
    stub: &Stub,
    args: &[&str],
    env: &[(&str, &str)],
    input: &[u8],
) -> (i32, String, String) {
    let mut child = wing_command(args, &stub.home)
        .envs(env.iter().copied())
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    let output = tokio::time::timeout(RUN_TIMEOUT, async {
        child.stdin.take().unwrap().write_all(input).await.unwrap();
        child.wait_with_output().await.unwrap()
    })
    .await
    .unwrap();
    (
        output.status.code().unwrap(),
        String::from_utf8(output.stdout).unwrap(),
        String::from_utf8(output.stderr).unwrap(),
    )
}

#[tokio::test]
async fn create_and_update_keep_exact_stdin_and_create_origin() {
    let stub = Stub::start(
        "write",
        vec![
            Reply::created("created_human"),
            Reply::created("created_agent"),
            Reply::created("created_agent"),
            Reply::ok("updated_dream"),
            Reply::ok("updated_dream"),
            Reply::ok("deleted"),
        ],
    )
    .await;
    let input = &WIRE["create_agent"];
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
    let args = [
        "memory",
        "create",
        "--summary",
        summary,
        "--content",
        content,
    ];
    let (code, stdout, stderr) = run_wing_with_env(&args, &stub.home, &env).await;
    assert_eq!(code, 0, "{stderr}");
    assert!(stdout.starts_with("Created [418] explicit · ts=2026-01-02T03:04:05.123456Z"));

    let env = [
        ("WING_SESSION_ID", session),
        ("WING_MODEL_NAME", model),
        ("WING_WORKSPACE", workspace),
    ];
    let (code, stdout, stderr) = run_with_stdin(
        &stub,
        &[
            "memory",
            "create",
            "--summary",
            summary,
            "--content",
            "-",
            "--json",
        ],
        &env,
        content.as_bytes(),
    )
    .await;
    assert_eq!(code, 0, "{stderr}");
    assert_json(&stdout, "created_agent");

    let env = [
        ("WING_SESSION_ID", session),
        ("WING_MODEL_NAME", model),
        ("WING_WORKSPACE", ""),
    ];
    let (code, stdout, stderr) = run_wing_with_env(&args, &stub.home, &env).await;
    assert_eq!(code, 0, "{stderr}");
    assert!(stdout.contains(&format!("session_id={session}")));
    assert!(stdout.contains(&format!("model_name={model}")));

    let other = [
        ("WING_SESSION_ID", "another-session"),
        ("WING_MODEL_NAME", ""),
    ];
    let (code, stdout, stderr) = run_with_stdin(
        &stub,
        &["memory", "update", "1842", "--content", "-", "--json"],
        &other,
        content.as_bytes(),
    )
    .await;
    assert_eq!(code, 0, "{stderr}");
    assert_json(&stdout, "updated_dream");

    let (code, stdout, stderr) = run_wing_with_env(
        &["memory", "update", "1842", "--summary", summary],
        &stub.home,
        &other,
    )
    .await;
    assert_eq!(code, 0, "{stderr}");
    assert!(stdout.starts_with("Updated [1842] dream"));
    for name in [
        "ts",
        "updated_at",
        "session_id",
        "workspace",
        "model_name",
        "message_uuid",
    ] {
        assert!(
            stdout.contains(&format!(
                "{name}={}",
                WIRE["updated_dream"][name].as_str().unwrap()
            )),
            "{stdout}"
        );
    }

    let (code, stdout, stderr) =
        run_wing_with_env(&["memory", "delete", "418", "--json"], &stub.home, &other).await;
    assert_eq!(code, 0, "{stderr}");
    assert_json(&stdout, "deleted");
    stub.assert_requests(&[
        ("POST /api/memory", &WIRE["create_human"]),
        ("POST /api/memory", &WIRE["create_agent"]),
        ("POST /api/memory", &WIRE["create_agent_without_workspace"]),
        ("PATCH /api/memory/1842", &WIRE["update_content"]),
        ("PATCH /api/memory/1842", &WIRE["update_summary"]),
        ("DELETE /api/memory/418", &Value::Null),
    ]);
}

#[tokio::test]
async fn list_search_and_get_preserve_filters_pagination_metadata_and_warnings() {
    let stub = Stub::start(
        "read",
        vec![
            Reply::ok("warned_empty_page"),
            Reply::ok("list_page"),
            Reply::ok("list_page"),
            Reply::ok("warned_empty_page"),
            Reply::ok("search_page"),
            Reply::ok("empty_page"),
            Reply::ok("trace_detail"),
            Reply::ok("trace_detail"),
            Reply::ok("explicit_detail"),
        ],
    )
    .await;
    let (code, stdout, stderr) = run_wing(&["memory", "list"], &stub.home).await;
    assert_eq!(code, 0, "{stderr}");
    assert_eq!(
        stdout,
        "Warning: History indexing is still catching up.\nNo matching memories.\n"
    );

    let mut args = vec![
        "memory",
        "list",
        "--source",
        "explicit",
        "--source",
        "dream",
        "--workspace",
        "/tmp/fixture",
        "--limit",
        "1",
        "--offset",
        "100",
    ];
    let (code, stdout, stderr) = run_wing(&args, &stub.home).await;
    assert_eq!(code, 0, "{stderr}");
    assert_eq!(
        stdout,
        "1 result(s) · next_offset=101\n[1842] dream · 2026-01-02 · edited  Check the gzip archive\n"
    );
    args.push("--json");
    let (code, stdout, stderr) = run_wing(&args, &stub.home).await;
    assert_eq!(code, 0, "{stderr}");
    assert_json(&stdout, "list_page");

    let filters = &WIRE["search_filtered"];
    let (code, stdout, stderr) = run_wing(
        &[
            "memory",
            "search",
            "--source",
            "trace",
            "--session-id",
            filters["session_id"].as_str().unwrap(),
            "--model-name",
            filters["model_name"].as_str().unwrap(),
            "--message-uuid",
            filters["message_uuid"].as_str().unwrap(),
            "--since",
            filters["since"].as_str().unwrap(),
            "--until",
            filters["until"].as_str().unwrap(),
            "--limit",
            "2",
            "--offset",
            "0",
            "--json",
            "--",
            "history.jsonl",
        ],
        &stub.home,
    )
    .await;
    assert_eq!(code, 0, "{stderr}");
    assert_json(&stdout, "warned_empty_page");

    let (code, stdout, stderr) = run_wing(&["memory", "search", "归档"], &stub.home).await;
    assert_eq!(code, 0, "{stderr}");
    assert!(stdout.starts_with("Warning: History indexing is still catching up.\n3 result(s)\n"));
    assert!(stdout.contains("[9007199254740993] trace · 2026-01-02  Bash · failed · gzip"));
    assert!(!stdout.contains("Preserve indentation"));

    let (code, stdout, stderr) = run_wing(
        &["memory", "search", "--json", "--", "--session-id"],
        &stub.home,
    )
    .await;
    assert_eq!(code, 0, "{stderr}");
    assert_json(&stdout, "empty_page");

    let trace_id = "9007199254740993";
    let (code, stdout, stderr) = run_wing(&["memory", "get", trace_id], &stub.home).await;
    assert_eq!(code, 0, "{stderr}");
    assert!(
        stdout.starts_with(
            "Warning: History indexing is still catching up.\n[9007199254740993] trace"
        )
    );
    assert!(stdout.contains(
        "message_uuid=c0de0000000000000000000000000029 · segment=2\nBash · failed\n$ gzip -t"
    ));
    let (code, stdout, stderr) = run_wing(&["memory", "get", trace_id, "--json"], &stub.home).await;
    assert_eq!(code, 0, "{stderr}");
    assert_json(&stdout, "trace_detail");

    let (code, stdout, stderr) = run_wing(&["memory", "get", "418"], &stub.home).await;
    assert_eq!(code, 0, "{stderr}");
    assert!(stdout.ends_with(
        "归档优先读 history.jsonl\nRead the plain history first.\n    Preserve indentation.\n"
    ));
    stub.assert_requests(&[
        ("POST /api/memory/list", &WIRE["list_default"]),
        ("POST /api/memory/list", &WIRE["list_filtered"]),
        ("POST /api/memory/list", &WIRE["list_filtered"]),
        ("POST /api/memory/search", &WIRE["search_filtered"]),
        ("POST /api/memory/search", &WIRE["search_text"]),
        ("POST /api/memory/search", &json!({"text": "--session-id"})),
        ("GET /api/memory/9007199254740993", &Value::Null),
        ("GET /api/memory/9007199254740993", &Value::Null),
        ("GET /api/memory/418", &Value::Null),
    ]);
}

#[tokio::test]
async fn rejects_legacy_syntax_malformed_inputs_and_incomplete_origin_before_http() {
    let stub = Stub::start("bad-input", vec![]).await;
    for args in [
        &["memory", "save"][..],
        &["memory", "query", "text"],
        &["memory", "search"],
        &["memory", "list", "--limit", "true"],
        &["memory", "list", "--source", "other"],
        &["memory", "get", "m_trace"],
        &["memory", "create", "--summary", "note"],
    ] {
        let (code, stdout, stderr) = run_wing(args, &stub.home).await;
        assert_eq!(code, 2, "{args:?}: {stderr}");
        assert!(stdout.is_empty());
    }
    let args = ["memory", "create", "--summary", "note", "--content", "text"];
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
    for args in [
        &["memory", "create", "--summary", "note", "--content", "-"][..],
        &["memory", "update", "418", "--content", "-"],
    ] {
        let (code, stdout, stderr) = run_with_stdin(&stub, args, &[], &[0xff]).await;
        assert_eq!(code, 1, "{stderr}");
        assert!(stdout.is_empty());
        assert!(
            stderr.contains("stdin content must be valid UTF-8"),
            "{stderr}"
        );
    }
    stub.assert_requests(&[]);
}

#[tokio::test]
async fn sends_signed_pagination_without_local_bounds_or_defaults() {
    let stub = Stub::start(
        "pagination",
        (0..4).map(|_| Reply::ok("empty_page")).collect(),
    )
    .await;
    for limit in ["0", "100", "101", "-1"] {
        let (code, stdout, stderr) = run_wing(
            &[
                "memory", "list", "--limit", limit, "--offset", "-1", "--json",
            ],
            &stub.home,
        )
        .await;
        assert_eq!(code, 0, "{stderr}");
        assert_json(&stdout, "empty_page");
    }
    stub.assert_requests(&[
        ("POST /api/memory/list", &json!({"limit": 0, "offset": -1})),
        (
            "POST /api/memory/list",
            &json!({"limit": 100, "offset": -1}),
        ),
        (
            "POST /api/memory/list",
            &json!({"limit": 101, "offset": -1}),
        ),
        ("POST /api/memory/list", &json!({"limit": -1, "offset": -1})),
    ]);
}

#[tokio::test]
async fn rejects_invalid_details_and_mismatched_ids_in_mutation_receipts() {
    let stub = Stub::start(
        "invalid-response",
        vec![
            Reply::ok("search_page"),
            Reply::ok("explicit_detail"),
            Reply::ok("updated_dream"),
            Reply::ok("deleted"),
        ],
    )
    .await;
    for (args, diagnostic, verify) in [
        (&["get", "418"][..], "error decoding response body", false),
        (&["get", "419"], "unexpected memory ID", false),
        (
            &["update", "418", "--summary", "new"],
            "unexpected memory ID",
            true,
        ),
        (&["delete", "419"], "unexpected memory ID", true),
    ] {
        let mut command = vec!["memory", "--json"];
        command.extend_from_slice(args);
        let (code, stdout, stderr) = run_wing(&command, &stub.home).await;
        assert_eq!(code, 1, "{stderr}");
        assert!(stdout.is_empty());
        assert!(stderr.contains(diagnostic), "{stderr}");
        assert_eq!(
            stderr.contains("The write may have committed"),
            verify,
            "{stderr}"
        );
    }
    stub.assert_requests(&[
        ("GET /api/memory/418", &Value::Null),
        ("GET /api/memory/419", &Value::Null),
        ("PATCH /api/memory/418", &json!({"summary": "new"})),
        ("DELETE /api/memory/419", &Value::Null),
    ]);
}

#[tokio::test]
async fn rejects_page_items_with_content_and_invalid_pagination_coordinates() {
    let detail = json!({"items": [WIRE["explicit_detail"]]});
    let mut null_content = detail.clone();
    null_content["items"][0]["content"] = Value::Null;
    let mut bad_id = WIRE["list_page"].clone();
    bad_id["items"][0]["id"] = 0.into();
    let mut negative_offset = WIRE["list_page"].clone();
    negative_offset["next_offset"] = (-1).into();
    let mut repeated_offset = WIRE["list_page"].clone();
    repeated_offset["next_offset"] = 100.into();
    let cases = [
        (detail, "error decoding response body"),
        (null_content, "error decoding response body"),
        (bad_id, "unexpected memory ID"),
        (negative_offset, "invalid memory next_offset"),
        (repeated_offset, "invalid memory next_offset"),
    ];
    let mut replies = Vec::new();
    for _ in 0..2 {
        replies.extend(cases.iter().map(|(body, _)| Reply {
            status: "200 OK",
            body: body.clone(),
        }));
    }
    let stub = Stub::start("invalid-page", replies).await;
    for args in [
        &["memory", "list", "--offset", "100", "--json"][..],
        &["memory", "search", "archive", "--offset", "100", "--json"],
    ] {
        for (_, diagnostic) in &cases {
            let (code, stdout, stderr) = run_wing(args, &stub.home).await;
            assert_eq!(code, 1, "{stderr}");
            assert!(stdout.is_empty());
            assert!(stderr.contains(diagnostic), "{stderr}");
        }
    }
    let list = json!({"offset": 100});
    let search = json!({"text": "archive", "offset": 100});
    stub.assert_requests(
        &[
            [("POST /api/memory/list", &list); 5],
            [("POST /api/memory/search", &search); 5],
        ]
        .concat(),
    );
}

#[tokio::test]
async fn rejects_empty_skipped_and_overflowing_next_offsets() {
    let empty = json!({"items": [], "next_offset": 100});
    let mut skipped = WIRE["list_page"].clone();
    skipped["next_offset"] = 12.into();
    let mut overflowing = skipped.clone();
    overflowing["next_offset"] = i64::MAX.into();
    let cases = [
        ("10", empty),
        ("10", skipped),
        ("9223372036854775807", overflowing),
    ];
    let stub = Stub::start(
        "invalid-next-offset",
        cases
            .iter()
            .map(|(_, body)| Reply {
                status: "200 OK",
                body: body.clone(),
            })
            .collect(),
    )
    .await;
    for (offset, _) in &cases {
        let (code, stdout, stderr) = run_wing(
            &[
                "memory", "list", "--limit", "1", "--offset", offset, "--json",
            ],
            &stub.home,
        )
        .await;
        assert_eq!(code, 1, "stdout={stdout} stderr={stderr}");
        assert!(stdout.is_empty());
        assert!(stderr.contains("invalid memory next_offset"), "{stderr}");
    }
    stub.assert_requests(&[
        ("POST /api/memory/list", &json!({"limit": 1, "offset": 10})),
        ("POST /api/memory/list", &json!({"limit": 1, "offset": 10})),
        (
            "POST /api/memory/list",
            &json!({"limit": 1, "offset": i64::MAX}),
        ),
    ]);
}

#[tokio::test]
async fn verifies_write_status_and_receipt_source_before_reporting_success() {
    let mut trace_receipt = Reply::ok("updated_dream");
    trace_receipt.body["source"] = "trace".into();
    let stub = Stub::start(
        "invalid-confirmation",
        vec![
            Reply::fixture("202 Accepted", "created_human"),
            Reply::fixture("202 Accepted", "updated_dream"),
            Reply::fixture("202 Accepted", "deleted"),
            Reply::created("updated_dream"),
            trace_receipt,
        ],
    )
    .await;
    let create = &[
        "memory",
        "create",
        "--summary",
        "note",
        "--content",
        "text",
        "--json",
    ][..];
    let update = &["memory", "update", "1842", "--summary", "note", "--json"][..];
    for (args, diagnostic) in [
        (create, "unexpected response status 202 (expected 201)"),
        (update, "unexpected response status 202 (expected 200)"),
        (
            &["memory", "delete", "418", "--json"],
            "unexpected response status 202 (expected 200)",
        ),
        (create, "memory create must return an explicit note"),
        (update, "memory update must return an editable note"),
    ] {
        let (code, stdout, stderr) = run_wing(args, &stub.home).await;
        assert_eq!(code, 1, "{stderr}");
        assert!(stdout.is_empty());
        assert!(stderr.contains(diagnostic), "{stderr}");
        assert!(stderr.contains("The write may have committed"), "{stderr}");
    }
    let create = json!({"summary": "note", "content": "text"});
    let update = json!({"summary": "note"});
    stub.assert_requests(&[
        ("POST /api/memory", &create),
        ("PATCH /api/memory/1842", &update),
        ("DELETE /api/memory/418", &Value::Null),
        ("POST /api/memory", &create),
        ("PATCH /api/memory/1842", &update),
    ]);
}

#[tokio::test]
async fn write_request_builder_errors_do_not_report_uncertain_commit() {
    let stub = Stub::start("builder-error", vec![]).await;
    std::fs::write(
        stub.home.join("core/config.yaml"),
        "gateway:\n  host: 'not a host'\n",
    )
    .unwrap();
    for args in [
        &["memory", "create", "--summary", "note", "--content", "text"][..],
        &["memory", "update", "418", "--summary", "note"],
        &["memory", "delete", "418"],
    ] {
        let (code, stdout, stderr) = run_wing(args, &stub.home).await;
        assert_eq!(code, 1, "{stderr}");
        assert!(stdout.is_empty());
        assert!(stderr.contains("builder error"), "{stderr}");
        assert!(!stderr.contains("may have committed"), "{stderr}");
    }
    stub.assert_requests(&[]);
}

#[tokio::test]
async fn all_mutations_preserve_errors_and_never_replay_writes() {
    let args = [
        (
            &["create", "--summary", "note", "--content", "text"][..],
            "POST /api/memory",
            json!({"summary": "note", "content": "text"}),
        ),
        (
            &["update", "418", "--summary", "note"],
            "PATCH /api/memory/418",
            json!({"summary": "note"}),
        ),
        (&["delete", "418"], "DELETE /api/memory/418", Value::Null),
    ];
    let cases = [
        ("503 Service Unavailable", "busy", false),
        ("503 Service Unavailable", "schema_error", false),
        ("503 Service Unavailable", "write_unconfirmed", true),
        ("503 Service Unavailable", "bare_write_unconfirmed", true),
        ("503 Service Unavailable", "unavailable", true),
        ("504 Gateway Timeout", "timed_out", true),
        ("504 Gateway Timeout", "bare_timed_out", true),
        ("303 See Other", "not_found", true),
        ("307 Temporary Redirect", "not_found", true),
        ("", "not_found", true),
    ];
    let stub = Stub::start(
        "delivery-errors",
        args.iter()
            .flat_map(|_| {
                cases.map(|(status, key, _)| {
                    if let Some(key) = key.strip_prefix("bare_") {
                        let mut reply = Reply::fixture(status, key);
                        reply.body.as_object_mut().unwrap().remove("detail");
                        reply
                    } else {
                        Reply::fixture(status, key)
                    }
                })
            })
            .collect(),
    )
    .await;
    let mut sent = Vec::new();
    for (args, line, body) in &args {
        for (status, key, ambiguous) in cases {
            let mut command = vec!["memory", "--json"];
            command.extend_from_slice(args);
            let (code, stdout, stderr) = run_wing(&command, &stub.home).await;
            assert_eq!(code, 1, "{args:?} {status}: {stderr}");
            assert!(stdout.is_empty());
            if status.is_empty() {
                assert!(stderr.contains("HTTP request failed"), "{stderr}");
            } else {
                assert!(
                    stderr.contains(&format!("API error ({})", &status[..3])),
                    "{stderr}"
                );
                let diagnostic = match key.strip_prefix("bare_") {
                    Some(key) => WIRE[key]["error"].as_str().unwrap(),
                    None => WIRE[key]["detail"].as_str().unwrap(),
                };
                assert!(stderr.contains(diagnostic), "{stderr}");
            }
            assert_eq!(
                stderr.matches("The write may have committed").count(),
                usize::from(ambiguous),
                "{stderr}"
            );
            if ambiguous {
                let guidance = if line.starts_with("POST") {
                    "wing memory search <keyword>"
                } else {
                    "wing memory get 418"
                };
                assert!(stderr.contains(guidance), "{stderr}");
            }
            sent.push((*line, body));
        }
    }
    stub.assert_requests(&sent);
}

#[tokio::test]
async fn missing_notes_and_read_only_traces_have_distinct_errors() {
    let stub = Stub::start(
        "rejected",
        vec![
            Reply::fixture("404 Not Found", "not_found"),
            Reply::fixture("404 Not Found", "not_found_with_paused_trace"),
            Reply::fixture("409 Conflict", "trace_read_only"),
            Reply::fixture("409 Conflict", "trace_read_only"),
            Reply::fixture("503 Service Unavailable", "schema_error"),
        ],
    )
    .await;
    for (args, key) in [
        (&["get", "1"][..], "not_found"),
        (&["get", "9007199254740993"], "not_found_with_paused_trace"),
        (
            &["update", "9007199254740993", "--summary", "note"],
            "trace_read_only",
        ),
        (&["delete", "9007199254740993"], "trace_read_only"),
        (&["list"], "schema_error"),
    ] {
        let mut command = vec!["memory", "--json"];
        command.extend_from_slice(args);
        let (code, stdout, stderr) = run_wing(&command, &stub.home).await;
        assert_eq!(code, 1, "{stderr}");
        assert!(stdout.is_empty());
        assert!(
            stderr.contains(WIRE[key]["detail"].as_str().unwrap()),
            "{stderr}"
        );
        assert!(!stderr.contains("The write may have committed"), "{stderr}");
    }
    stub.assert_requests(&[
        ("GET /api/memory/1", &Value::Null),
        ("GET /api/memory/9007199254740993", &Value::Null),
        (
            "PATCH /api/memory/9007199254740993",
            &json!({"summary": "note"}),
        ),
        ("DELETE /api/memory/9007199254740993", &Value::Null),
        ("POST /api/memory/list", &WIRE["list_default"]),
    ]);
}

#[cfg(unix)]
#[tokio::test]
async fn confirmed_writes_succeed_even_if_receipt_output_fails() {
    let stub = Stub::start(
        "closed-stdout",
        vec![
            Reply::created("created_human"),
            Reply::ok("updated_dream"),
            Reply::ok("deleted"),
        ],
    )
    .await;
    let input = &WIRE["create_human"];
    for (args, receipt) in [
        (
            &[
                "create",
                "--summary",
                input["summary"].as_str().unwrap(),
                "--content",
                input["content"].as_str().unwrap(),
            ][..],
            "Created [418]",
        ),
        (
            &["update", "1842", "--summary", "new", "--json"],
            "Updated [1842]",
        ),
        (&["delete", "418"], "Deleted [418]"),
    ] {
        let mut command = vec!["memory"];
        command.extend_from_slice(args);
        let child = wing_command(&command, &stub.home)
            .stdout(common::e2e::closed_stdout())
            .spawn()
            .unwrap();
        let output = tokio::time::timeout(RUN_TIMEOUT, child.wait_with_output())
            .await
            .unwrap()
            .unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(0), "{stderr}");
        assert!(
            stderr.contains(&format!("{receipt}, but could not write the receipt")),
            "{stderr}"
        );
    }
    stub.assert_requests(&[
        ("POST /api/memory", input),
        ("PATCH /api/memory/1842", &json!({"summary": "new"})),
        ("DELETE /api/memory/418", &Value::Null),
    ]);
}
