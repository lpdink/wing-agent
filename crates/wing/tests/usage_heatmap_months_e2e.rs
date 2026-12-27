//! Run the usage dashboard against a loopback stub with a fixed response range.

use std::sync::{Arc, Mutex};

use chrono::{Datelike, NaiveDate};
use serde_json::json;
use tokio::io::AsyncWriteExt;
use tokio::net::TcpStream;
use wing_api_client::models::{UsageMeasures, UsageRange, UsageResponse, UsageRow};

mod common;

use common::e2e::{RUN_TIMEOUT, read_head, request_target, start_fake_gateway, wing_command};

struct Stub {
    since: NaiveDate,
    until: NaiveDate,
    requests: Mutex<Vec<String>>,
}

impl Stub {
    fn report(&self, group: &str) -> UsageResponse {
        let totals = UsageMeasures {
            sessions: 1,
            user_messages: 1,
            human_messages: 1,
            llm_calls: 1,
            prompt_tokens: 1200,
            completion_tokens: 10,
            ..UsageMeasures::default()
        };
        let row = |key: String, active: bool| UsageRow {
            key,
            measures: if active {
                totals.clone()
            } else {
                UsageMeasures::default()
            },
            ..UsageRow::default()
        };
        let rows = match group {
            "day" => self
                .since
                .iter_days()
                .take_while(|day| *day <= self.until)
                .map(|day| row(day.to_string(), day == self.until))
                .collect(),
            "origin" => vec![row("me".into(), true), row("agents".into(), false)],
            "model" => vec![row("stub/model".into(), true)],
            _ => unreachable!(),
        };
        UsageResponse {
            range: UsageRange {
                since: self.since.to_string(),
                until: self.until.to_string(),
                data_since: Some(self.since.to_string()),
            },
            group_by: group.into(),
            rows,
            totals,
            truncated: false,
        }
    }
}

async fn handle(mut stream: TcpStream, stub: Arc<Stub>) {
    let Some(head) = read_head(&mut stream, &mut Vec::new()).await else {
        return;
    };
    let request = head.lines().next().unwrap_or_default();
    let target = request_target(&head);
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    let mut params: Vec<_> = query.split('&').filter(|param| !param.is_empty()).collect();
    params.sort_unstable();
    let method = request.split_whitespace().next().unwrap_or_default();
    stub.requests
        .lock()
        .unwrap()
        .push(format!("{method} {path} {}", params.join("&")));

    let (status, body) = match (method, path) {
        ("GET", "/api/health") => (
            "200 OK",
            json!({"service": "wing-gateway", "status": "ok", "version": "test", "uptime": 1})
                .to_string(),
        ),
        ("GET", "/api/usage") => match params
            .iter()
            .find_map(|param| param.strip_prefix("group_by="))
        {
            Some(group @ ("day" | "origin" | "model")) => (
                "200 OK",
                serde_json::to_string(&stub.report(group)).unwrap(),
            ),
            _ => ("400 Bad Request", "{}".into()),
        },
        _ => ("404 Not Found", "{}".into()),
    };
    let response = format!(
        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\n\
         Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len(),
    );
    stream.write_all(response.as_bytes()).await.unwrap();
}

#[tokio::test]
async fn dashboard_labels_the_response_range_and_keeps_activity_and_queries() {
    for (requested_since, since, until, expected_months) in [
        ("all", "2025-12-31", "2025-12-31", &["Dec"][..]),
        ("2026-08-02", "2026-08-02", "2026-08-02", &["Aug"]),
        ("2026-12-20", "2026-12-20", "2027-01-10", &["Dec", "Jan"]),
    ] {
        let stub = Arc::new(Stub {
            since: since.parse().unwrap(),
            until: until.parse().unwrap(),
            requests: Mutex::default(),
        });
        let (home, _) = start_fake_gateway("wing-usage-months", until, stub.clone(), handle).await;
        let args = ["usage", "--since", requested_since, "--until", until];
        let mut command = wing_command(&args, &home);
        command
            .env_clear()
            .env("HOME", &home)
            .env("WING_HOME", &home)
            .env("WING_GATEWAY_CMD", home.join("no-gateway-executable"))
            .env("TOKIO_WORKER_THREADS", "2")
            .env("NO_COLOR", "1");
        let output = tokio::time::timeout(RUN_TIMEOUT, command.output()).await;
        std::fs::remove_dir_all(home).unwrap();
        let output = output.expect("wing usage timed out").unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{args:?}: {stderr}");
        assert!(stderr.is_empty(), "{args:?}: {stderr}");

        let mut requests = stub.requests.lock().unwrap().clone();
        requests.sort_unstable();
        assert_eq!(
            requests,
            [
                "GET /api/health ".into(),
                format!("GET /api/usage group_by=day&since={requested_since}&until={until}"),
                format!(
                    "GET /api/usage group_by=model&limit=5&since={requested_since}&until={until}"
                ),
                format!("GET /api/usage group_by=origin&since={requested_since}&until={until}"),
            ],
        );

        let stdout = String::from_utf8(output.stdout).unwrap();
        let lines: Vec<_> = stdout.lines().collect();
        assert!(lines[0].contains(&format!("{since} → {until}")), "{stdout}");
        let columns = usize::try_from(
            ((stub.until - stub.since).num_days()
                + i64::from(stub.since.weekday().num_days_from_monday()))
                / 7
                + 1,
        )
        .unwrap();
        for (index, line) in lines[3..10].iter().enumerate() {
            let mut cells = vec!["·"; columns];
            if index == stub.until.weekday().num_days_from_monday() as usize {
                cells[columns - 1] = "░";
            }
            let actual: Vec<_> = line[8..].split_whitespace().collect();
            assert_eq!(actual, cells, "{args:?}: {stdout}");
        }
        let months: Vec<_> = lines[2].split_whitespace().collect();
        assert_eq!(months, expected_months, "{args:?}: {stdout}");
    }
}
