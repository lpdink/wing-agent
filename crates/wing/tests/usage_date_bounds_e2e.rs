//! Exercise the CLI's date gate against a stub that counts health probes too.

use std::collections::HashMap;
use std::path::PathBuf;
use std::process::Output;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use chrono::{Days, NaiveDate, Utc};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};
use tokio::net::TcpStream;
use tokio::process::Command;
use tokio::time::timeout;
use wing_api_client::models::UsageMeasures;

mod common;

use common::e2e::{
    RUN_TIMEOUT, read_request, request_target, send_json_with_status, start_fake_gateway,
    wing_command,
};

const HEALTH: &str = "/api/health";
const USAGE: &str = "/api/usage";

#[derive(Default)]
struct State {
    requests: Vec<String>,
    fail_next_usage: bool,
}

struct Gateway {
    state: Arc<Mutex<State>>,
    home: PathBuf,
}

impl Gateway {
    async fn start(tag: &str, fail_next_usage: bool) -> Self {
        let state = Arc::new(Mutex::new(State {
            fail_next_usage,
            ..State::default()
        }));
        let (home, _) =
            start_fake_gateway("wing-usage-date", tag, state.clone(), handle_connection).await;
        Self { state, home }
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut command = wing_command(args, &self.home);
        // Keep gateway discovery away from the caller's settings and auto-start binaries.
        command
            .env_clear()
            .env("HOME", &self.home)
            .env("WING_HOME", &self.home)
            .env("PATH", &self.home)
            .env("TZ", "UTC")
            .current_dir(&self.home);
        command
    }

    async fn run(&self, args: &[&str], deadline: Duration) -> Output {
        let child = self.command(args).spawn().unwrap();
        timeout(deadline, child.wait_with_output())
            .await
            .unwrap_or_else(|_| panic!("`wing {args:?}` did not exit naturally"))
            .unwrap()
    }

    fn take_requests(&self) -> Vec<String> {
        std::mem::take(&mut self.state.lock().unwrap().requests)
    }
}

impl Drop for Gateway {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.home);
    }
}

async fn handle_connection(mut stream: TcpStream, state: Arc<Mutex<State>>) {
    let mut buffer = Vec::new();
    while let Some((head, _body)) = read_request(&mut stream, &mut buffer).await {
        let target = request_target(&head);
        let (path, query) = target.split_once('?').unwrap_or((target, ""));
        let unavailable = {
            let mut state = state.lock().unwrap();
            state.requests.push(target.to_owned());
            path == USAGE && std::mem::take(&mut state.fail_next_usage)
        };
        let (status, body) = match path {
            HEALTH => (
                "200 OK",
                json!({"service": "wing-gateway", "status": "ok", "version": "test", "uptime": 1}),
            ),
            USAGE if unavailable => (
                "503 Service Unavailable",
                json!({"error": "unavailable", "detail": "synthetic outage"}),
            ),
            USAGE => {
                let params: HashMap<_, _> = url::form_urlencoded::parse(query.as_bytes()).collect();
                (
                    "200 OK",
                    json!({
                        "range": {"since": params["since"], "until": params["until"], "data_since": null},
                        "group_by": params["group_by"],
                        "totals": UsageMeasures::default(),
                        "rows": [],
                        "truncated": false,
                    }),
                )
            }
            _ => ("404 Not Found", json!({"detail": "unexpected request"})),
        };
        if send_json_with_status(&mut stream, status, &body.to_string())
            .await
            .is_err()
        {
            return;
        }
    }
}

async fn assert_rejected(
    gateway: &Gateway,
    mode: &[&str],
    field: &str,
    raw: &str,
    deadline: Duration,
) {
    let mut args = vec!["usage"];
    args.extend_from_slice(mode);
    if field == "--until" {
        args.extend(["--since", "all"]);
    }
    args.extend([field, raw]);
    let output = gateway.run(&args, deadline).await;
    let requests = gateway.take_requests();
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(requests.is_empty(), "{args:?} contacted {requests:?}");
    assert_eq!(output.status.code(), Some(1), "{args:?}: {stderr}");
    assert!(output.stdout.is_empty(), "{args:?}: {:?}", output.stdout);
    assert_eq!(stderr.lines().count(), 1, "{args:?}: {stderr}");
    assert!(
        stderr.starts_with(&format!("wing usage error: invalid {field}: {raw:?}")),
        "{stderr}"
    );
    assert!(stderr.contains("0001-01-01 to 9999-12-31"), "{stderr}");
}

#[tokio::test]
async fn invalid_dates_exit_before_any_gateway_requests() {
    let gateway = Gateway::start("invalid", false).await;
    for raw in [
        "100000000d",
        "15000000w",
        "4000000m",
        "300000y",
        "106751991167d",
        "106751991168d",
        "9223372036854775807d",
        "3000y",
        "0000-01-01",
        "+10000-01-01",
        "9223372036854775807w",
        "0d",
        "2026-02-29",
    ] {
        for field in ["--since", "--until"] {
            assert_rejected(&gateway, &["--json"], field, raw, RUN_TIMEOUT).await;
        }
    }
    assert_rejected(
        &gateway,
        &["--json", "--watch"],
        "--since",
        "3000y",
        Duration::from_secs(2),
    )
    .await;
}

#[tokio::test]
async fn invalid_dates_also_gate_text_dashboard_and_model_detail() {
    let gateway = Gateway::start("text", false).await;
    for mode in [&[][..], &["--by", "model"][..]] {
        assert_rejected(&gateway, mode, "--since", "106751991168d", RUN_TIMEOUT).await;
        assert_rejected(&gateway, mode, "--until", "0000-01-01", RUN_TIMEOUT).await;
    }
}

fn usage_target(since: &str, until: &str) -> String {
    format!("{USAGE}?since={since}&until={until}&group_by=day")
}

async fn assert_valid(
    gateway: &Gateway,
    args: &[&str],
    expected_window: impl Fn(NaiveDate) -> (String, String),
) {
    let before = Utc::now().date_naive();
    let output = gateway.run(args, RUN_TIMEOUT).await;
    let after = Utc::now().date_naive();
    let requests = gateway.take_requests();
    assert_eq!(
        output.status.code(),
        Some(0),
        "{args:?}: {:?}",
        output.stderr
    );
    assert!(output.stderr.is_empty(), "{args:?}: {:?}", output.stderr);
    let response: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert!(
        [before, after].into_iter().any(|day| {
            let (since, until) = expected_window(day);
            requests == [HEALTH.to_string(), usage_target(&since, &until)]
                && response["range"]["since"] == since
                && response["range"]["until"] == until
        }),
        "{args:?}: {requests:?}, {response}"
    );
}

#[tokio::test]
async fn valid_relative_and_literal_windows_reach_the_gateway() {
    let gateway = Gateway::start("valid", false).await;
    for (raw, days) in [("7d", 7), ("1y", 365)] {
        assert_valid(&gateway, &["usage", "--json", "--since", raw], |today| {
            (
                today.checked_sub_days(Days::new(days)).unwrap().to_string(),
                today.to_string(),
            )
        })
        .await;
        assert_valid(
            &gateway,
            &["usage", "--json", "--since", "all", "--until", raw],
            |today| {
                (
                    "all".into(),
                    today.checked_sub_days(Days::new(days)).unwrap().to_string(),
                )
            },
        )
        .await;
    }
    assert_valid(
        &gateway,
        &["usage", "--json", "--since", "today"],
        |today| (today.to_string(), today.to_string()),
    )
    .await;
    for day in ["0001-01-01", "9999-12-31", "2024-02-29"] {
        assert_valid(
            &gateway,
            &["usage", "--json", "--since", day, "--until", day],
            |_| (day.into(), day.into()),
        )
        .await;
    }
}

#[tokio::test]
async fn a_valid_watch_recovers_from_a_503_with_the_same_window() {
    let gateway = Gateway::start("watch-recovery", true).await;
    let (since, until) = ("2026-10-16", "2026-10-23");
    let mut child = gateway
        .command(&[
            "usage", "--json", "--watch", "--since", since, "--until", until,
        ])
        .spawn()
        .unwrap();
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    let line = timeout(RUN_TIMEOUT, lines.next_line())
        .await
        .expect("watch should recover and emit a report")
        .unwrap()
        .expect("watch stdout should stay open until recovery");
    child.kill().await.unwrap();
    let mut stderr = String::new();
    child
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut stderr)
        .await
        .unwrap();

    let report: Value = serde_json::from_str(line.trim_start_matches("\x1b[2J\x1b[H")).unwrap();
    assert_eq!(report["range"]["since"], since);
    assert_eq!(report["range"]["until"], until);
    assert_eq!(stderr.lines().count(), 1, "{stderr}");
    assert!(
        stderr.starts_with("wing usage error: ") && stderr.contains("503"),
        "{stderr}"
    );
    let query = usage_target(since, until);
    let requests = gateway.take_requests();
    assert!(requests.len() >= 3, "{requests:?}");
    assert_eq!(requests[0], HEALTH);
    assert!(
        requests[1..].iter().all(|request| request == &query),
        "{requests:?}"
    );
}
