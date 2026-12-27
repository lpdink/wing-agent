//! Run the real `wing cache` CLI against an isolated replay of the cache endpoints.

use std::path::PathBuf;
use std::process::Output;
use std::sync::{Arc, Mutex};

use chrono::{NaiveDateTime, TimeDelta};
use serde_json::{Value, json};
use tokio::net::TcpStream;
use url::Url;
use wing_api_client::models::{CacheFork, CacheReportResponse};

#[path = "common/e2e.rs"]
#[allow(dead_code)]
mod e2e;
use e2e::{
    RUN_TIMEOUT, read_request, request_target, send_json_with_status, start_fake_gateway,
    wing_command,
};

const SESSION_A: &str = "20261018-154102-aaaa1111";
const SESSION_B: &str = "20261018-154102-bbbb2222";
const LAST_FORK: &str = "2026-10-18T15:40:54.900";
const HEALTH: &str = "GET /api/health";
const LIST: &str = "GET /api/session/list";
const CACHE: &str = "GET /api/session/cache";

type Requests = Arc<Mutex<Vec<String>>>;

struct Gateway {
    home: PathBuf,
    requests: Requests,
}

impl Gateway {
    async fn start(tag: &str, sessions: Value, a_forks: usize) -> Self {
        let requests = Requests::default();
        let state = (requests.clone(), sessions, a_forks);
        let (home, _) = start_fake_gateway("wing-cache-why", tag, state, serve).await;
        Self { home, requests }
    }

    async fn query(&self, args: &[&str], session: &str, limit: u32, automatic: bool) -> Output {
        let mut expected = vec![HEALTH.to_owned()];
        if automatic {
            expected.push(LIST.to_owned());
        }
        expected.push(format!("{CACHE} {session:?} --limit {limit}"));
        self.run(args, &expected).await
    }

    async fn run(&self, args: &[&str], expected: &[String]) -> Output {
        let mut all_args = vec!["cache"];
        all_args.extend_from_slice(args);
        let child = wing_command(&all_args, &self.home)
            .env_clear()
            .env("HOME", &self.home)
            .env("USERPROFILE", &self.home)
            .env("WING_HOME", &self.home)
            .env("WING_GATEWAY_CMD", self.home.join("missing-gateway"))
            .current_dir(&self.home)
            .spawn()
            .unwrap();
        let output = tokio::time::timeout(RUN_TIMEOUT, child.wait_with_output())
            .await
            .unwrap_or_else(|_| {
                panic!(
                    "wing {all_args:?} did not exit in {}s",
                    RUN_TIMEOUT.as_secs()
                )
            })
            .unwrap();
        let requests = std::mem::take(&mut *self.requests.lock().unwrap());
        assert_eq!(requests, expected, "wing {all_args:?}: {output:?}");
        output
    }
}

impl Drop for Gateway {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.home);
    }
}

async fn serve(mut stream: TcpStream, (requests, sessions, a_forks): (Requests, Value, usize)) {
    let mut buffer = Vec::new();
    while let Some((head, _)) = read_request(&mut stream, &mut buffer).await {
        let method = head.split_whitespace().next().unwrap();
        let url = Url::parse(&format!("http://localhost{}", request_target(&head))).unwrap();
        let mut request = format!("{method} {}", url.path());
        let (status, body) = match request.as_str() {
            HEALTH => (
                "200 OK",
                json!({"service": "wing-gateway", "status": "ok", "version": "test", "uptime": 1}),
            ),
            LIST => ("200 OK", json!({"sessions": sessions})),
            CACHE => {
                let mut query: Vec<_> = url.query_pairs().collect();
                query.sort_by(|(left, _), (right, _)| left.cmp(right));
                let [(limit_key, limit), (sid_key, sid)] = query.as_slice() else {
                    panic!("unexpected cache query: {url}");
                };
                assert_eq!(
                    (sid_key.as_ref(), limit_key.as_ref()),
                    ("session_id", "limit")
                );
                let limit: usize = limit.parse().unwrap();
                request.push_str(&format!(" {sid:?} --limit {limit}"));
                match sid.as_ref() {
                    "missing-route" => ("404 Not Found", json!({"detail": "Not Found"})),
                    _ => ("200 OK", json!(ledger(sid, limit, a_forks))),
                }
            }
            _ => ("404 Not Found", json!({"detail": "unexpected request"})),
        };
        requests.lock().unwrap().push(request);
        if send_json_with_status(&mut stream, status, &body.to_string())
            .await
            .is_err()
        {
            return;
        }
    }
}

fn ledger(sid: &str, limit: usize, a_forks: usize) -> CacheReportResponse {
    let count = match sid {
        SESSION_A => a_forks,
        "empty" => 0,
        _ => 1,
    };
    let newest = if sid == SESSION_A && count == 1 {
        "2026-10-18T15:41:02.123"
    } else {
        "2026-10-18T15:41:02.900"
    };
    let newest = newest.parse::<NaiveDateTime>().unwrap();
    let forks = (0..count.min(limit))
        .map(|row| CacheFork {
            ts: (newest - TimeDelta::milliseconds(400 * row as i64))
                .format("%Y-%m-%dT%H:%M:%S%.3f")
                .to_string(),
            label: "skills:demo".into(),
            kind: "insert".into(),
            verdict: "prefix_broken".into(),
            ..CacheFork::default()
        })
        .collect();
    CacheReportResponse {
        forks,
        ..CacheReportResponse::default()
    }
}

fn session_list(latest: &str) -> Value {
    json!([SESSION_A, SESSION_B].map(|id| {
        let second = u8::from(id == latest);
        json!({"id": id, "last_interaction": format!("2026-10-18T15:42:0{second}.000")})
    }))
}

fn ok(output: Output) -> String {
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert!(output.stderr.is_empty(), "{output:?}");
    String::from_utf8(output.stdout).unwrap()
}

fn error(output: Output) -> String {
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert!(output.stdout.is_empty(), "{output:?}");
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(stderr.starts_with("wing cache error: "), "{stderr}");
    stderr
}

fn assert_fork(text: &str, session: &str, row: usize) {
    let mut lines = text.lines();
    assert_eq!(
        lines.next(),
        Some(format!("FORK  #{row}  + skills:demo (insert)").as_str())
    );
    assert_eq!(
        lines.next(),
        Some(format!("  session  {session:?}").as_str())
    );
}

fn assert_scope(error: &str, sid: &str, limit: u32) {
    assert!(
        error.contains(&format!("session {sid:?} (--limit {limit}):")),
        "{error}"
    );
}

#[tokio::test]
async fn why_identifies_the_session_when_recent_activity_changes() {
    for sid in [SESSION_A, SESSION_B] {
        let gateway = Gateway::start(sid, session_list(sid), 1).await;
        for selector in ["1", "10-18 15:41:02"] {
            let output = ok(gateway.query(&["--why", selector], sid, 20, true).await);
            assert_fork(&output, sid, 1);
        }
        for (selector, reason) in [("2", "out of range"), ("10-19", "no fork matches")] {
            let output = error(gateway.query(&["--why", selector], sid, 20, true).await);
            assert_scope(&output, sid, 20);
            assert!(output.contains(reason), "{output}");
        }
    }

    let gateway = Gateway::start("explicit", session_list(SESSION_B), 1).await;
    let args = [SESSION_A, "--limit", "1", "--why"];
    let output = ok(gateway
        .query(&[&args[..], &["1"]].concat(), SESSION_A, 1, false)
        .await);
    assert_fork(&output, SESSION_A, 1);
    let output = error(
        gateway
            .query(&[&args[..], &["10-19"]].concat(), SESSION_A, 1, false)
            .await,
    );
    assert_scope(&output, SESSION_A, 1);
}

#[tokio::test]
async fn missing_timestamp_guides_json_lookup_with_the_same_window() {
    let gateway = Gateway::start("window", session_list(SESSION_B), 21).await;
    let output = error(
        gateway
            .query(
                &[
                    SESSION_A,
                    "--limit",
                    "50",
                    "--why",
                    "2026-10-18T15:41:02.999",
                ],
                SESSION_A,
                50,
                false,
            )
            .await,
    );
    assert_scope(&output, SESSION_A, 50);
    assert!(
        output.contains("no fork matches") && output.contains("21 fork(s)"),
        "{output}"
    );
    let (_, guidance) = output
        .split_once("To see the raw timestamps in this window,")
        .unwrap_or_else(|| panic!("missing JSON follow-up guidance: {output}"));
    assert!(
        guidance.contains("this session ID (shown quoted and escaped)")
            && guidance.contains("the shown --limit")
            && guidance.contains("replacing --why and its value with --json"),
        "{output}"
    );
    assert!(!output.contains("`wing cache --json`"), "{output}");

    for (args, sid, limit, automatic, count) in [
        (&["--json"][..], SESSION_B, 20, true, 1),
        (&[SESSION_A, "--json"][..], SESSION_A, 20, false, 20),
        (
            &[SESSION_A, "--limit", "50", "--json"][..],
            SESSION_A,
            50,
            false,
            21,
        ),
    ] {
        let output = ok(gateway.query(args, sid, limit, automatic).await);
        let report: Value = serde_json::from_str(&output).unwrap();
        assert_eq!(report["resolved_session_id"], sid);
        let forks = report["forks"].as_array().unwrap();
        assert_eq!(forks.len(), count);
        if count == 21 {
            assert_eq!(forks[20]["ts"], LAST_FORK);
        }
    }

    for selector in ["21", LAST_FORK] {
        let output = ok(gateway
            .query(
                &[SESSION_A, "--limit", "50", "--why", selector],
                SESSION_A,
                50,
                false,
            )
            .await);
        assert_fork(&output, SESSION_A, 21);
    }
    for (selector, reason) in [
        ("10-18 15:41:02", "3 table rows match"),
        ("22", "the table lists 21 fork(s)"),
        ("", "--why needs a value"),
    ] {
        let output = error(
            gateway
                .query(
                    &[SESSION_A, "--limit", "50", "--why", selector],
                    SESSION_A,
                    50,
                    false,
                )
                .await,
        );
        assert_scope(&output, SESSION_A, 50);
        assert!(output.contains(reason), "{output}");
    }
}

#[tokio::test]
async fn why_quotes_session_data_and_preserves_other_failures() {
    let gateway = Gateway::start("edges", json!([]), 1).await;
    for (sid, display) in [
        ("  中文 '双\" 引号  ", r#""  中文 '双\" 引号  ""#),
        ("line\nnext\u{1b}[31m", r#""line\nnext\u{1b}[31m""#),
    ] {
        let success = ok(gateway.query(&[sid, "--why", "1"], sid, 20, false).await);
        assert_eq!(
            success.lines().nth(1).unwrap(),
            format!("  session  {display}")
        );
        let failure = error(
            gateway
                .query(&[sid, "--why", "10-19"], sid, 20, false)
                .await,
        );
        assert!(
            failure.contains(&format!("session {display} (--limit 20):")),
            "{failure}"
        );
        assert_eq!(failure.lines().count(), 1, "{failure}");
        assert!(!success.contains('\u{1b}') && !failure.contains('\u{1b}'));
    }

    let empty = error(
        gateway
            .query(&["empty", "--why", "1"], "empty", 20, false)
            .await,
    );
    assert_scope(&empty, "empty", 20);
    assert!(empty.contains("the table lists 0 fork(s)"), "{empty}");
    let missing_route = error(
        gateway
            .query(&["missing-route", "--why", "1"], "missing-route", 20, false)
            .await,
    );
    assert!(
        missing_route.contains("session missing-route:")
            && missing_route.contains("the gateway does not serve /api/session/cache"),
        "{missing_route}"
    );

    let list_requests = [HEALTH.to_owned(), LIST.to_owned()];
    let output = error(gateway.run(&["--why", "1"], &list_requests).await);
    assert!(output.contains("no sessions found"), "{output}");
    let gateway = Gateway::start(
        "invalid-time",
        json!([{"id": SESSION_A, "last_interaction": "invalid"}]),
        1,
    )
    .await;
    let output = error(gateway.run(&["--why", "1"], &list_requests).await);
    assert!(
        output.contains("no session reports a usable last-interaction time"),
        "{output}"
    );

    for (args, reason) in [
        (&["--why", "1", "--json"][..], "cannot be combined"),
        (
            &["--limit", "201", "--why", "1"][..],
            "--limit must be between",
        ),
    ] {
        let output = error(gateway.run(args, &[]).await);
        assert!(output.contains(reason), "{output}");
    }
}
