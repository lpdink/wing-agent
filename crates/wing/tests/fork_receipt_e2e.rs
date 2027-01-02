//! Exercise fork receipts through the real CLI and an isolated HTTP listener.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::process::Output;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::AsyncWriteExt;
use tokio::net::{TcpListener, TcpStream};

#[path = "common/e2e.rs"]
#[allow(dead_code)]
mod e2e;

use e2e::{read_request, request_path, request_target};

const SOURCE: &str = "src-合成-000000000000000073";
const NODE: &str = "9af63471-2b82-4239-bbc5-123456789abc";
const NEW_ID: &str = "fork-新会话-000000000000000073";
const PADDED_ID: &str = " src-合成-000000000000000073 ";
const DRAFT: &str = "P73_SYNTHETIC_DRAFT";
const UNKNOWN: &str = "fork outcome unknown";
const REVIEW_COMMAND: &str = "wing ps --all --json";
const FORK: &str = "POST /api/session/fork";
const RESUME: &str = "POST /api/session/resume";
const PROCESS_TIMEOUT: Duration = Duration::from_secs(4);
const CREATED_AT: &str = "2026-07-06T12:00:00";
const WORKSPACE: &str = "/synthetic";

#[derive(Clone, Copy)]
enum Reply {
    Drop,
    Truncate,
    Http(&'static str, &'static str),
    Resume,
    Fork(&'static str, Option<&'static str>),
    NewCandidate { disconnect: bool },
    List,
}

const NOT_LOADED: Reply = Reply::Http("404 Not Found", r#"{"detail":"not loaded"}"#);
const NODE_MISSING: Reply = Reply::Http(
    "404 Not Found",
    r#"{"error":"not_found","detail":"unknown node"}"#,
);
const ARCHIVED: Reply = Reply::Http("404 Not Found", r#"{"error":"session_archived"}"#);

#[derive(Default)]
struct Script {
    replies: VecDeque<Reply>,
    requests: Vec<(String, Value)>,
    candidates: Vec<String>,
}

struct FakeGateway {
    home: PathBuf,
    script: Arc<Mutex<Script>>,
}

impl FakeGateway {
    async fn start(tag: &str, replies: &[Reply]) -> Self {
        let script = Arc::new(Mutex::new(Script {
            replies: replies.iter().copied().collect(),
            ..Script::default()
        }));
        let (home, _) =
            e2e::start_fake_gateway("wing-fork-receipt", tag, script.clone(), serve).await;
        Self { home, script }
    }

    async fn fork(&self, node: &str, json: bool) -> Output {
        let mut args = vec!["fork", SOURCE, "--at", node];
        if json {
            args.push("--json");
        }
        run(&args, &self.home).await
    }

    fn assert_requests(&self, expected: &[(&str, Value)]) {
        let script = self.script.lock().unwrap();
        assert!(script.replies.is_empty(), "unconsumed responses");
        let actual: Vec<_> = script
            .requests
            .iter()
            .map(|(request, body)| (request.as_str(), body.clone()))
            .collect();
        assert_eq!(actual, expected);
    }
}

impl Drop for FakeGateway {
    fn drop(&mut self) {
        std::fs::remove_dir_all(&self.home).unwrap();
    }
}

async fn run(args: &[&str], home: &Path) -> Output {
    let mut command = e2e::wing_command(args, home);
    command
        .env_clear()
        .env("WING_HOME", home)
        .env("HOME", home)
        .env("USERPROFILE", home)
        .env("WING_GATEWAY_CMD", home.join("gateway-is-disabled"))
        .current_dir(home);
    if let Some(profile) = std::env::var_os("LLVM_PROFILE_FILE") {
        command.env("LLVM_PROFILE_FILE", profile);
    }
    let child = command.spawn().unwrap();
    tokio::time::timeout(PROCESS_TIMEOUT, child.wait_with_output())
        .await
        .unwrap_or_else(|_| panic!("wing {args:?} timed out"))
        .unwrap()
}

async fn serve(mut stream: TcpStream, script: Arc<Mutex<Script>>) {
    let Some((head, bytes)) = read_request(&mut stream, &mut Vec::new()).await else {
        return;
    };
    let method = head.split_ascii_whitespace().next().unwrap();
    if (method, request_path(&head)) == ("GET", "/api/health") {
        send_health(&mut stream).await;
        return;
    }
    let reply = {
        let mut script = script.lock().unwrap();
        let body = if bytes.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&bytes).unwrap()
        };
        script
            .requests
            .push((format!("{method} {}", request_target(&head)), body));
        script.replies.pop_front()
    };
    match reply {
        Some(Reply::Drop) => {}
        Some(Reply::Truncate) => {
            let prefix = format!(r#"{{"draft":"{DRAFT}","#);
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{prefix}",
                prefix.len() + 42
            );
            stream.write_all(response.as_bytes()).await.unwrap();
        }
        Some(Reply::Http(status, body)) => respond(&mut stream, status, body).await,
        Some(Reply::Resume) => {
            respond(
                &mut stream,
                "200 OK",
                &json!({"session_id": SOURCE}).to_string(),
            )
            .await;
        }
        Some(Reply::Fork(id, draft)) => send_receipt(&mut stream, id, draft).await,
        Some(Reply::NewCandidate { disconnect }) => {
            let id = {
                let mut script = script.lock().unwrap();
                let id = format!("candidate-{}", script.candidates.len() + 1);
                script.candidates.push(id.clone());
                id
            };
            if !disconnect {
                send_receipt(&mut stream, &id, Some("")).await;
            }
        }
        Some(Reply::List) => {
            let sessions: Vec<_> = script
                .lock()
                .unwrap()
                .candidates
                .iter()
                .map(String::as_str)
                .chain([SOURCE, "unrelated-root"])
                .map(|id| json!({"id": id, "created_at": CREATED_AT, "workspace": WORKSPACE}))
                .collect();
            respond(
                &mut stream,
                "200 OK",
                &json!({"sessions": sessions}).to_string(),
            )
            .await;
        }
        None => respond(&mut stream, "400 Bad Request", "unexpected request").await,
    }
}

async fn respond(stream: &mut TcpStream, status: &str, body: &str) {
    let response = format!(
        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\n\
         Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(response.as_bytes()).await.unwrap();
}

async fn send_health(stream: &mut TcpStream) {
    respond(
        stream,
        "200 OK",
        r#"{"service":"wing-gateway","status":"ok","version":"test","uptime":1}"#,
    )
    .await;
}

async fn send_receipt(stream: &mut TcpStream, id: &str, draft: Option<&str>) {
    respond(
        stream,
        "200 OK",
        &json!({"session_id": id, "draft": draft}).to_string(),
    )
    .await;
}

fn fork_request(node: &str) -> (&'static str, Value) {
    (
        FORK,
        json!({"source_session_id": SOURCE, "target_uuid": node}),
    )
}

fn fork_requests(node: &str, attempts: usize) -> Vec<(&'static str, Value)> {
    let mut requests = vec![fork_request(node)];
    if attempts > 1 {
        requests.push((RESUME, json!({"session_id": SOURCE})));
    }
    if attempts > 2 {
        requests.push(fork_request(node));
    }
    requests
}

fn assert_confirmed(output: Output, node: &str, id: &str, draft: Option<&str>, json: bool) {
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert!(output.stderr.is_empty(), "{output:?}");
    let stdout = String::from_utf8(output.stdout).unwrap();
    if json {
        assert_eq!(
            serde_json::from_str::<Value>(&stdout).unwrap(),
            json!({"session_id": id, "source_session_id": SOURCE, "target_uuid": node, "draft": draft})
        );
    } else {
        let preview = draft.filter(|text| !text.is_empty()).unwrap_or("-");
        assert_eq!(
            stdout,
            format!(
                "session_id:  {id}\nsource:      {SOURCE}\nat:          {node}\ndraft:       {preview}\n"
            )
        );
    }
}

fn is_unknown(output: &Output, node: &str, reason: &str) -> bool {
    let stderr = std::str::from_utf8(&output.stderr).unwrap();
    output.status.code() == Some(1)
        && output.stdout.is_empty()
        && stderr.lines().count() == 1
        && stderr.matches(UNKNOWN).count() == 1
        && stderr.contains(&format!("{SOURCE:?}"))
        && stderr.contains(&format!("--at {node:?}"))
        && stderr.contains(reason)
        && stderr.contains("may already have been created")
        && stderr.contains("retry can create another copy")
        && stderr.contains("creation time and working directory")
        && stderr.contains(REVIEW_COMMAND)
        && stderr.contains("candidate evidence only")
        && stderr.contains("A fork may have succeeded even if the list is empty.")
        && !stderr.contains("--parent")
        && !stderr.contains(DRAFT)
}

#[tokio::test]
async fn unconfirmed_receipts_only_emit_guidance() {
    use Reply::*;
    type Case = (&'static str, &'static str, &'static [Reply], &'static str);
    let cases: &[Case] = &[
        ("drop-before-write", "current", &[Drop], "HTTP request"),
        (
            "drop-after-write",
            "current",
            &[NewCandidate { disconnect: true }],
            "HTTP request",
        ),
        ("short-body", NODE, &[Truncate], "HTTP response"),
        (
            "malformed-json",
            NODE,
            &[Http("200 OK", "{")],
            "HTTP response",
        ),
        (
            "no-id",
            NODE,
            &[Http("200 OK", r#"{"draft":"P73_SYNTHETIC_DRAFT"}"#)],
            "HTTP response",
        ),
        (
            "server-error",
            NODE,
            &[Http("500 Internal Server Error", DRAFT)],
            "HTTP 500",
        ),
        (
            "unavailable",
            NODE,
            &[Http("503 Service Unavailable", DRAFT)],
            "HTTP 503",
        ),
        (
            "request-timeout",
            NODE,
            &[Http("408 Request Timeout", DRAFT)],
            "HTTP 408",
        ),
        (
            "hydrated-then-drop",
            NODE,
            &[NOT_LOADED, Resume, Drop],
            "HTTP request",
        ),
        (
            "empty-id",
            NODE,
            &[Fork("", Some(DRAFT))],
            "empty session ID",
        ),
        (
            "source-id",
            NODE,
            &[Fork(SOURCE, Some(DRAFT))],
            "source session ID",
        ),
        (
            "redirect-without-location",
            NODE,
            &[Http("302 Found", DRAFT)],
            "HTTP 302",
        ),
        (
            "escaped-target",
            "say \"雪\"\n\u{1b}[0m",
            &[Drop],
            "HTTP request",
        ),
    ];
    let mut failures = Vec::new();
    for &(name, node, replies, reason) in cases {
        for json in [false, true] {
            let tag = format!("{name}-{json}");
            let gateway = FakeGateway::start(&tag, replies).await;
            let output = gateway.fork(node, json).await;
            gateway.assert_requests(&fork_requests(node, replies.len()));
            if !is_unknown(&output, node, reason) {
                failures.push((tag, output));
            }
        }
    }
    assert!(
        failures.is_empty(),
        "incorrect fork outcomes: {failures:#?}"
    );
}

#[tokio::test]
async fn rejected_and_confirmed_forks_keep_their_receipts() {
    use Reply::*;
    let rejected: &[(&str, &[Reply], &str)] = &[
        (
            "bad-request",
            &[Http("400 Bad Request", "bad node")],
            "API error (400): bad node",
        ),
        (
            "conflict",
            &[Http("409 Conflict", "conflict")],
            "API error (409): conflict",
        ),
        (
            "validation",
            &[Http("422 Unprocessable Content", "invalid target")],
            "API error (422): invalid target",
        ),
        (
            "setup-mode",
            &[Http(
                "503 Service Unavailable",
                r#"{"error":"setup_mode","detail":"setup required"}"#,
            )],
            "API error (503): setup required",
        ),
        (
            "missing-after-resume",
            &[NOT_LOADED, Resume, NODE_MISSING],
            "API error (404): unknown node",
        ),
        (
            "archived",
            &[NOT_LOADED, ARCHIVED],
            "wing archive --restore",
        ),
        (
            "resume-disconnect",
            &[NOT_LOADED, Drop],
            "HTTP request failed",
        ),
    ];
    for &(name, replies, detail) in rejected {
        for json in [false, true] {
            let gateway = FakeGateway::start(&format!("{name}-{json}"), replies).await;
            let output = gateway.fork(NODE, json).await;
            gateway.assert_requests(&fork_requests(NODE, replies.len()));
            assert_eq!(output.status.code(), Some(1), "{name}: {output:?}");
            assert!(output.stdout.is_empty(), "{name}: {output:?}");
            let stderr = String::from_utf8(output.stderr).unwrap();
            assert!(stderr.contains(detail), "{name}: {stderr}");
            assert!(!stderr.contains(UNKNOWN), "{name}: {stderr}");
            assert!(!stderr.contains(REVIEW_COMMAND), "{name}: {stderr}");
        }
    }
    for (name, node, prelude, id, draft) in [
        ("node", NODE, &[][..], NEW_ID, Some(DRAFT)),
        ("current", "current", &[][..], NEW_ID, Some("")),
        (
            "hydrated",
            NODE,
            &[NOT_LOADED, Resume][..],
            NEW_ID,
            Some(DRAFT),
        ),
        ("spaces", NODE, &[][..], PADDED_ID, Some(DRAFT)),
        ("null-draft", NODE, &[][..], NEW_ID, None),
    ] {
        let replies = [prelude, &[Fork(id, draft)]].concat();
        for json in [false, true] {
            let gateway = FakeGateway::start(&format!("{name}-{json}"), &replies).await;
            let output = gateway.fork(node, json).await;
            gateway.assert_requests(&fork_requests(node, replies.len()));
            assert_confirmed(output, node, id, draft, json);
        }
    }
}

#[tokio::test]
async fn refused_fork_connection_keeps_the_transport_error() {
    for json in [false, true] {
        let gateway = FakeGateway {
            home: e2e::scratch_home("wing-fork-receipt", &format!("connection-refused-{json}")),
            script: Arc::default(),
        };
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        std::fs::write(
            gateway.home.join("core/config.yaml"),
            format!("gateway:\n  host: 127.0.0.1\n  port: {port}\n"),
        )
        .unwrap();
        let mut health = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let (head, _) = read_request(&mut stream, &mut Vec::new()).await.unwrap();
            assert_eq!(request_target(&head), "/api/health");
            drop(listener);
            send_health(&mut stream).await;
        });
        let output = gateway.fork(NODE, json).await;
        match tokio::time::timeout(PROCESS_TIMEOUT, &mut health).await {
            Ok(result) => result.unwrap(),
            Err(_) => {
                health.abort();
                panic!("fake gateway did not serve the health probe: {output:?}");
            }
        }
        assert_eq!(output.status.code(), Some(1), "{output:?}");
        assert!(output.stdout.is_empty(), "{output:?}");
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert!(stderr.contains("HTTP request failed"), "{stderr}");
        assert!(!stderr.contains(UNKNOWN), "{stderr}");
    }
}

#[tokio::test]
async fn explicit_repeat_can_create_another_candidate() {
    let gateway = FakeGateway::start(
        "explicit-repeat",
        &[
            Reply::NewCandidate { disconnect: true },
            Reply::NewCandidate { disconnect: false },
            Reply::List,
            Reply::List,
        ],
    )
    .await;
    let failed = gateway.fork("current", true).await;
    assert_eq!(gateway.script.lock().unwrap().candidates, ["candidate-1"]);
    let repeated = gateway.fork("current", true).await;
    assert_confirmed(repeated, "current", "candidate-2", Some(""), true);
    for (flags, expected) in [
        (
            &[][..],
            vec!["candidate-1", "candidate-2", SOURCE, "unrelated-root"],
        ),
        (&["--parent", SOURCE][..], vec![]),
    ] {
        let args = [&["ps", "--all", "--json"][..], flags].concat();
        let output = run(&args, &gateway.home).await;
        assert_eq!(output.status.code(), Some(0), "{output:?}");
        assert!(output.stderr.is_empty(), "{output:?}");
        let rows: Vec<Value> = serde_json::from_slice(&output.stdout).unwrap();
        for row in &rows {
            assert_eq!(row["created_at"], CREATED_AT);
            assert_eq!(row["workspace"], WORKSPACE);
        }
        let ids: Vec<_> = rows.iter().map(|row| row["id"].as_str().unwrap()).collect();
        assert_eq!(ids, expected);
    }
    let parent_query = format!(
        "GET /api/session/list?parent={}",
        url::form_urlencoded::byte_serialize(SOURCE.as_bytes()).collect::<String>()
    );
    gateway.assert_requests(&[
        fork_request("current"),
        fork_request("current"),
        ("GET /api/session/list", Value::Null),
        (&parent_query, Value::Null),
    ]);
    assert!(is_unknown(&failed, "current", "HTTP request"), "{failed:?}");
}
