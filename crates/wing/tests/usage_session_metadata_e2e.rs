//! Exercise optional session metadata through the CLI and an isolated HTTP stub.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::process::Output;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;
use tokio::process::Command;
use tokio::time::{sleep, timeout};
use wing_api_client::models::{UsageMeasures, UsageRange, UsageResponse, UsageRow};

#[path = "common/e2e.rs"]
#[allow(dead_code)]
mod e2e;
use e2e::{RUN_TIMEOUT, read_head, request_target, send_json_with_status, start_fake_gateway};

const SESSION_ARGS: &[&str] = &["--by", "session", "--session", "root"];
const TIMEOUT_ALLOWANCE: Duration = Duration::from_millis(2750);
const STALL: Duration = Duration::from_secs(5);
const EMPTY_LIST: &str = r#"{"sessions":[]}"#;
const TITLES: &str = r#"{"sessions":[{"id":"root","name":"PARENT"},{"id":"child","name":"CHILD","parent_session_id":"root"}]}"#;
const RECOVERED: &str = r#"{"sessions":[{"id":"root","name":"RECOVERED"}]}"#;
const ERROR_BODY: &str = r#"{"error":"unavailable","detail":"private test response body"}"#;
const CLEAR: &str = "\x1b[2J\x1b[H";

#[derive(Clone, Copy)]
enum ListReply {
    Ready(&'static str, &'static str),
    LateHeaders,
    InvalidHttp,
    Split {
        status: &'static str,
        header_delay: Duration,
        body_delay: Duration,
    },
    Drip,
}

impl ListReply {
    fn split_body(status: &'static str, body_delay: Duration) -> Self {
        Self::Split {
            status,
            header_delay: Duration::ZERO,
            body_delay,
        }
    }
}

struct State {
    usage_status: &'static str,
    report: UsageResponse,
    replies: VecDeque<ListReply>,
    requests: Vec<(String, Instant)>,
}

struct Stub {
    state: Arc<Mutex<State>>,
    home: PathBuf,
}

impl Stub {
    async fn start(tag: &str, report: UsageResponse, replies: &[ListReply]) -> Self {
        let state = Arc::new(Mutex::new(State {
            usage_status: "200 OK",
            report,
            replies: replies.iter().copied().collect(),
            requests: Vec::new(),
        }));
        let (home, _) = start_fake_gateway("wing-usage-metadata", tag, state.clone(), serve).await;
        Self { state, home }
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut command = e2e::wing_command(&[], &self.home);
        command
            .env_clear()
            .current_dir(&self.home)
            .env("HOME", &self.home)
            .env("WING_HOME", &self.home)
            .env("NO_COLOR", "1")
            .env("TERM", "xterm")
            .env("COLUMNS", "140")
            .args(["usage", "--since", "2026-10-23", "--until", "2026-10-23"])
            .args(args);
        if let Some(profile) = std::env::var_os("LLVM_PROFILE_FILE") {
            command.env("LLVM_PROFILE_FILE", profile);
        }
        command
    }

    async fn run(&self, args: &[&str]) -> Output {
        timeout(RUN_TIMEOUT, self.command(args).output())
            .await
            .expect("usage exited")
            .unwrap()
    }

    fn times(&self, path: &str) -> Vec<Instant> {
        self.state
            .lock()
            .unwrap()
            .requests
            .iter()
            .filter(|(request, _)| request.split('?').next() == Some(path))
            .map(|(_, instant)| *instant)
            .collect()
    }
}

impl Drop for Stub {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.home);
    }
}

async fn serve(mut stream: TcpStream, state: Arc<Mutex<State>>) {
    let mut buf = Vec::new();
    while let Some(head) = read_head(&mut stream, &mut buf).await {
        let target = request_target(&head);
        let (path, _) = target.split_once('?').unwrap_or((target, ""));
        state
            .lock()
            .unwrap()
            .requests
            .push((target.into(), Instant::now()));
        let result = match path {
            "/api/health" => {
                send_json_with_status(
                    &mut stream,
                    "200 OK",
                    r#"{"service":"wing-gateway","status":"ok","version":"test","uptime":1}"#,
                )
                .await
            }
            "/api/usage" => {
                let (status, body) = usage_reply(target, &state.lock().unwrap());
                send_json_with_status(&mut stream, status, &body).await
            }
            "/api/session/list" => {
                let reply = state
                    .lock()
                    .unwrap()
                    .replies
                    .pop_front()
                    .unwrap_or(ListReply::LateHeaders);
                send_list_reply(&mut stream, reply).await
            }
            _ => send_json_with_status(&mut stream, "404 Not Found", "{}").await,
        };
        if result.is_err() {
            return;
        }
    }
}

fn usage_reply(target: &str, state: &State) -> (&'static str, String) {
    if state.usage_status != "200 OK" {
        return (state.usage_status, ERROR_BODY.into());
    }
    let mut report = state.report.clone();
    report.group_by = target
        .split(['?', '&'])
        .find_map(|part| part.strip_prefix("group_by="))
        .unwrap_or("day")
        .into();
    let frame = state
        .requests
        .iter()
        .filter(|(request, _)| request.starts_with("/api/usage?"))
        .count() as i64;
    if report.totals.has_flow() {
        report.totals.completion_tokens += frame - 1;
        if let Some(child) = report.rows.first_mut() {
            child.measures.completion_tokens += frame - 1;
        }
    }
    ("200 OK", serde_json::to_string(&report).unwrap())
}

async fn send_list_reply(stream: &mut TcpStream, reply: ListReply) -> std::io::Result<()> {
    let (status, body, split, drip) = match reply {
        ListReply::Ready(status, body) => return send_json_with_status(stream, status, body).await,
        ListReply::InvalidHttp => {
            stream.write_all(b"not an HTTP response\r\n\r\n").await?;
            return stream.shutdown().await;
        }
        ListReply::LateHeaders => {
            sleep(STALL).await;
            return send_json_with_status(stream, "200 OK", TITLES).await;
        }
        ListReply::Split {
            status,
            header_delay,
            body_delay,
        } => {
            if !header_delay.is_zero() {
                sleep(header_delay).await;
            }
            let body = if status == "200 OK" {
                TITLES
            } else {
                ERROR_BODY
            };
            (status, body, body_delay, false)
        }
        ListReply::Drip => ("200 OK", TITLES, Duration::from_millis(400), true),
    };
    let head = format!(
        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n",
        body.len()
    );
    stream.write_all(head.as_bytes()).await?;
    let bytes = body.as_bytes();
    stream.write_all(&bytes[..1]).await?;
    if drip {
        for byte in &bytes[1..14] {
            sleep(split).await;
            stream.write_all(&[*byte]).await?;
        }
        stream.write_all(&bytes[14..]).await
    } else {
        sleep(split).await;
        stream.write_all(&bytes[1..]).await
    }
}

fn measures(sessions: i64, calls: i64, prompt: i64, completion: i64) -> UsageMeasures {
    UsageMeasures {
        sessions,
        llm_calls: calls,
        user_messages: calls,
        prompt_tokens: prompt,
        cached_tokens: prompt / 2,
        completion_tokens: completion,
        ..UsageMeasures::default()
    }
}

fn report() -> UsageResponse {
    UsageResponse {
        range: UsageRange {
            since: "2026-10-23".into(),
            until: "2026-10-23".into(),
            data_since: Some("2026-10-22".into()),
        },
        group_by: "session".into(),
        rows: vec![
            UsageRow {
                key: "child".into(),
                parent_session_id: Some("root".into()),
                measures: measures(1, 3, 330, 33),
                ..UsageRow::default()
            },
            UsageRow {
                key: "root".into(),
                measures: measures(1, 1, 110, 11),
                ..UsageRow::default()
            },
        ],
        totals: measures(2, 4, 440, 44),
        truncated: true,
    }
}

fn successful(output: Output) -> (String, String) {
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(output.status.success(), "{}: {stderr}", output.status);
    (String::from_utf8(output.stdout).unwrap(), stderr)
}

fn cells<'a>(text: &'a str, key: &str) -> Vec<&'a str> {
    text.lines()
        .filter_map(|line| line.strip_prefix('┃')?.strip_suffix('┃'))
        .map(|line| line.split('│').map(str::trim).collect::<Vec<_>>())
        .find(|cells| cells.first() == Some(&key))
        .unwrap_or_else(|| panic!("missing row {key:?} in {text}"))
}

fn assert_warning(stderr: &str, reason: &str) {
    let messages: Vec<_> = stderr.lines().collect();
    assert_eq!(messages.len(), 1, "{stderr:?}");
    for expected in ["session list", "title", "who", reason] {
        assert!(messages[0].contains(expected), "{stderr:?}");
    }
    assert!(!stderr.contains("private test response body"), "{stderr}");
}

#[tokio::test]
async fn session_list_deadline_covers_headers_and_both_bodies() {
    let args = [SESSION_ARGS, &["--tree"]].concat();
    let empty = Stub::start(
        "empty-list",
        report(),
        &[ListReply::Ready("200 OK", EMPTY_LIST)],
    )
    .await;
    let (expected, stderr) = successful(empty.run(&args).await);
    assert!(stderr.is_empty(), "{stderr}");
    assert!(expected.find("root").unwrap() < expected.find("└─ child").unwrap());
    assert_eq!(
        cells(&expected, "└─ child"),
        ["└─ child", "—", "—", "3", "3", "330", "50.00%", "33"]
    );
    assert_eq!(cells(&expected, "total").last(), Some(&"44"));
    assert!(expected.contains("… more session (raise --limit)"));

    for (name, reply) in [
        ("headers", ListReply::LateHeaders),
        ("success-body", ListReply::split_body("200 OK", STALL)),
        (
            "error-body",
            ListReply::split_body("503 Unavailable", STALL),
        ),
        ("drip", ListReply::Drip),
        (
            "headers-plus-success-body",
            ListReply::Split {
                status: "200 OK",
                header_delay: Duration::from_millis(1200),
                body_delay: Duration::from_millis(1500),
            },
        ),
        (
            "headers-plus-error-body",
            ListReply::Split {
                status: "503 Unavailable",
                header_delay: Duration::from_millis(1200),
                body_delay: Duration::from_millis(1500),
            },
        ),
    ] {
        let stub = Stub::start(name, report(), &[reply]).await;
        let output = stub.run(&args).await;
        assert_eq!(stub.times("/api/usage").len(), 1, "{name}");
        let requests = stub.times("/api/session/list");
        assert_eq!(requests.len(), 1, "{name}");
        let elapsed = requests[0].elapsed();
        assert!(elapsed <= TIMEOUT_ALLOWANCE, "{name} took {elapsed:?}");
        let (table, warning) = successful(output);
        assert_eq!(table, expected, "{name}");
        assert_warning(&warning, "timed out after 2s");
    }
}

#[tokio::test]
async fn fast_errors_degrade_flat_rows_and_success_keeps_available_metadata() {
    let empty = Stub::start(
        "flat-empty",
        report(),
        &[ListReply::Ready("200 OK", EMPTY_LIST)],
    )
    .await;
    let (expected, stderr) = successful(empty.run(SESSION_ARGS).await);
    assert!(stderr.is_empty(), "{stderr}");
    assert!(expected.find("child").unwrap() < expected.find("root").unwrap());
    for (tag, reply, reason) in [
        (
            "503",
            ListReply::Ready("503 Unavailable", ERROR_BODY),
            "HTTP 503",
        ),
        (
            "decode",
            ListReply::Ready("200 OK", r#"{"sessions":5}"#),
            "invalid response",
        ),
        ("invalid-http", ListReply::InvalidHttp, "transport error"),
    ] {
        let stub = Stub::start(tag, report(), &[reply]).await;
        let (text, stderr) = successful(stub.run(SESSION_ARGS).await);
        assert_eq!(text, expected);
        assert_warning(&stderr, reason);
        assert!(!stderr.contains("timed out"), "{stderr}");
    }

    for (tag, reply, root, child) in [
        (
            "slow-success",
            ListReply::split_body("200 OK", Duration::from_millis(500)),
            ["PARENT", "me"],
            ["CHILD", "agents"],
        ),
        (
            "missing-child",
            ListReply::Ready("200 OK", RECOVERED),
            ["RECOVERED", "me"],
            ["—", "—"],
        ),
        (
            "blank-name",
            ListReply::Ready("200 OK", r#"{"sessions":[{"id":"root","name":" "}]}"#),
            ["—", "me"],
            ["—", "—"],
        ),
    ] {
        let stub = Stub::start(tag, report(), &[reply]).await;
        let (text, stderr) = successful(stub.run(SESSION_ARGS).await);
        assert_eq!(cells(&text, "root")[1..3], root);
        assert_eq!(cells(&text, "child")[1..3], child);
        assert!(stderr.is_empty(), "{stderr}");
        assert_eq!(stub.times("/api/session/list").len(), 1, "{tag}");
    }
}

#[tokio::test]
async fn empty_and_totals_only_reports_skip_session_metadata() {
    for (tag, response, expected) in [
        (
            "zero-anchor",
            UsageResponse {
                rows: vec![UsageRow {
                    key: "root".into(),
                    ..UsageRow::default()
                }],
                totals: UsageMeasures::default(),
                truncated: false,
                ..report()
            },
            "No activity in this range",
        ),
        (
            "no-usage",
            UsageResponse {
                rows: vec![],
                totals: UsageMeasures::default(),
                range: UsageRange {
                    data_since: None,
                    ..report().range
                },
                truncated: false,
                ..report()
            },
            "No usage data yet",
        ),
        (
            "only-totals",
            UsageResponse {
                rows: vec![],
                ..report()
            },
            "total",
        ),
    ] {
        let stub = Stub::start(tag, response, &[]).await;
        let (text, stderr) = successful(stub.run(SESSION_ARGS).await);
        assert!(text.contains(expected), "{text}");
        assert!(stderr.is_empty(), "{stderr}");
        assert_eq!(stub.times("/api/usage").len(), 1, "{tag}");
        assert!(stub.times("/api/session/list").is_empty(), "{tag}");
    }
}

#[tokio::test]
async fn watch_discards_unavailable_metadata_and_joins_each_new_list() {
    let stub = Stub::start(
        "watch",
        report(),
        &[
            ListReply::Ready("200 OK", TITLES),
            ListReply::split_body("200 OK", STALL),
            ListReply::Ready("503 Unavailable", ERROR_BODY),
            ListReply::Ready("200 OK", RECOVERED),
        ],
    )
    .await;
    let mut child = stub
        .command(&[SESSION_ARGS, &["--tree", "--watch"]].concat())
        .spawn()
        .unwrap();
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    let mut frames = Vec::new();
    timeout(RUN_TIMEOUT, async {
        for _ in 0..4 {
            let mut frame = String::new();
            loop {
                let line = lines.next_line().await.unwrap().expect("watch output");
                let end = line.contains("… more session");
                frame.push_str(&line);
                frame.push('\n');
                if end {
                    break;
                }
            }
            frames.push(frame);
        }
    })
    .await
    .expect("four complete watch frames");
    child.kill().await.unwrap();
    let mut stderr = String::new();
    child
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut stderr)
        .await
        .unwrap();

    for (index, (frame, title)) in frames
        .iter()
        .zip(["PARENT", "—", "—", "RECOVERED"])
        .enumerate()
    {
        assert!(frame.starts_with(CLEAR), "{frame}");
        assert_eq!(cells(frame, "root")[1], title);
        assert_eq!(
            cells(frame, "└─ child")[1],
            if index == 0 { "CHILD" } else { "—" }
        );
        assert_eq!(
            cells(frame, "total").last().unwrap(),
            &(44 + index).to_string()
        );
    }
    let warnings: Vec<_> = stderr.lines().collect();
    assert_eq!(warnings.len(), 2, "{stderr}");
    assert_warning(warnings[0], "timed out after 2s");
    assert_warning(warnings[1], "HTTP 503");
    let usage = stub.times("/api/usage");
    let lists = stub.times("/api/session/list");
    assert_eq!(usage.len(), 4);
    assert_eq!(lists.len(), 4);
    assert!(usage[2] - lists[1] <= Duration::from_millis(4750));
}

#[tokio::test]
async fn main_errors_json_and_other_reports_do_not_query_the_session_list() {
    let main_error = Stub::start("main-error", report(), &[]).await;
    main_error.state.lock().unwrap().usage_status = "503 Unavailable";
    let output = main_error.run(SESSION_ARGS).await;
    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty());
    assert!(
        String::from_utf8(output.stderr)
            .unwrap()
            .contains("wing usage error:")
    );
    assert_eq!(main_error.times("/api/usage").len(), 1);
    assert!(main_error.times("/api/session/list").is_empty());

    let json = Stub::start("json", report(), &[]).await;
    let json_args = [SESSION_ARGS, &["--json"]].concat();
    let (text, stderr) = successful(json.run(&json_args).await);
    assert_eq!(
        serde_json::from_str::<Value>(&text).unwrap(),
        json!(report())
    );
    assert!(stderr.is_empty(), "{stderr}");
    assert_eq!(json.times("/api/usage").len(), 1);
    assert!(json.times("/api/session/list").is_empty());

    let watch_json = Stub::start("watch-json", report(), &[]).await;
    let mut child = watch_json
        .command(&[json_args.as_slice(), &["--watch"]].concat())
        .spawn()
        .unwrap();
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    timeout(RUN_TIMEOUT, async {
        for frame in 0..2 {
            let line = lines.next_line().await.unwrap().expect("JSON watch output");
            let mut expected = report();
            expected.totals.completion_tokens += frame;
            expected.rows[0].measures.completion_tokens += frame;
            assert_eq!(
                serde_json::from_str::<Value>(line.trim_start_matches(CLEAR)).unwrap(),
                json!(expected)
            );
        }
    })
    .await
    .expect("two JSON watch frames");
    child.kill().await.unwrap();
    let mut stderr = String::new();
    child
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut stderr)
        .await
        .unwrap();
    assert!(stderr.is_empty(), "{stderr}");
    assert_eq!(watch_json.times("/api/usage").len(), 2);
    assert!(watch_json.times("/api/session/list").is_empty());

    for dim in [
        "day",
        "model",
        "tool",
        "workspace",
        "agent",
        "origin",
        "dashboard",
    ] {
        let mut response = report();
        response.rows[0].key = "2026-10-23".into();
        response.rows[1].key = "2026-10-22".into();
        let stub = Stub::start(dim, response, &[]).await;
        let args = ["--by", dim];
        let (text, stderr) =
            successful(stub.run(if dim == "dashboard" { &[] } else { &args }).await);
        assert!(!text.is_empty());
        assert!(stderr.is_empty(), "{stderr}");
        assert_eq!(
            stub.times("/api/usage").len(),
            if dim == "dashboard" { 3 } else { 1 }
        );
        assert!(stub.times("/api/session/list").is_empty(), "{dim}");
    }
}

#[cfg(unix)]
#[tokio::test]
async fn a_closed_stdout_keeps_sigpipe_and_emits_no_metadata_warning() {
    use std::os::unix::process::ExitStatusExt;

    let stub = Stub::start(
        "closed-stdout",
        report(),
        &[ListReply::Ready("503 Unavailable", ERROR_BODY)],
    )
    .await;
    let child = stub
        .command(SESSION_ARGS)
        .stdout(e2e::closed_stdout())
        .spawn()
        .unwrap();
    let output = timeout(RUN_TIMEOUT, child.wait_with_output())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(output.status.signal(), Some(libc::SIGPIPE));
    assert!(output.stderr.is_empty(), "{:?}", output.stderr);
}
