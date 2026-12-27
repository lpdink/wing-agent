//! The subtree scope selects usage data for every grouping. Only session text draws a tree.

use std::sync::{Arc, Mutex};

use serde_json::json;
use tokio::net::TcpStream;
use wing_api_client::models::{UsageMeasures, UsageRange, UsageResponse, UsageRow};

#[allow(dead_code)]
#[path = "common/e2e.rs"]
mod e2e;

use e2e::{
    read_request, request_target, run_wing_with_env, send_json_with_status, start_fake_gateway,
};

const SINCE: &str = "2026-10-01";
const UNTIL: &str = "2026-10-03";
const MORE_TOOLS: &str = "… more tool (raise --limit)";

struct Stub {
    usage: String,
    requests: Mutex<Vec<String>>,
}

async fn handle_connection(mut stream: TcpStream, stub: Arc<Stub>) {
    let mut buffer = Vec::new();
    while let Some((head, _)) = read_request(&mut stream, &mut buffer).await {
        let target = request_target(&head);
        let method = head.split_whitespace().next().unwrap_or_default();
        stub.requests
            .lock()
            .unwrap()
            .push(format!("{method} {target}"));
        let (status, body) = match target.split('?').next().unwrap_or_default() {
            "/api/health" => (
                "200 OK",
                r#"{"service":"wing-gateway","status":"ok","version":"test","uptime":1}"#,
            ),
            "/api/usage" => ("200 OK", stub.usage.as_str()),
            "/api/session/list" => ("200 OK", r#"{"sessions":[]}"#),
            _ => ("404 Not Found", "{}"),
        };
        if send_json_with_status(&mut stream, status, body)
            .await
            .is_err()
        {
            return;
        }
    }
}

fn report(group: &str, keys: &[&str], truncated: bool) -> UsageResponse {
    let measures = |value, sessions| {
        if group == "tool" {
            UsageMeasures {
                sessions,
                tool_calls: value,
                tool_time_ms: value * 10,
                ..UsageMeasures::default()
            }
        } else {
            UsageMeasures {
                sessions,
                llm_calls: sessions,
                prompt_tokens: value,
                ..UsageMeasures::default()
            }
        }
    };
    // The last two model rows tie in key order, with display names in the opposite order.
    let values = if group == "model" {
        [90, 9, 9]
    } else {
        [90, 9, 1]
    };
    let rows = keys
        .iter()
        .zip(values)
        .map(|(&key, value)| UsageRow {
            key: key.into(),
            label: match key {
                "fake/Zed" => Some("Amber".into()),
                "fake/Ace" => Some("Zebra".into()),
                "fake/Mid" => Some("Blue".into()),
                _ => None,
            },
            parent_session_id: match key {
                "child" => Some("root".into()),
                "leaf" => Some("child".into()),
                _ => None,
            },
            measures: measures(value, 1),
        })
        .collect();
    let full_len = if truncated { 3 } else { keys.len() };
    UsageResponse {
        range: UsageRange {
            since: SINCE.into(),
            until: UNTIL.into(),
            data_since: Some(SINCE.into()),
        },
        group_by: group.into(),
        totals: measures(values[..full_len].iter().sum(), full_len as i64),
        rows,
        truncated,
    }
}

async fn check_detail(
    group: &str,
    keys: &[&str],
    rows: &[(&str, i64)],
    value_col: usize,
    cut: bool,
) {
    let report = report(group, keys, cut);
    let stub = Arc::new(Stub {
        usage: serde_json::to_string(&report).unwrap(),
        requests: Mutex::new(Vec::new()),
    });
    let tag = if cut { "tool-cut" } else { group };
    let (home, _) = start_fake_gateway(
        "wing-usage-tree-order",
        tag,
        stub.clone(),
        handle_connection,
    )
    .await;
    let ranked = !matches!(group, "day" | "origin");
    let mut expected_rows = rows.to_vec();
    let total = if group == "tool" {
        report.totals.tool_calls
    } else {
        report.totals.prompt_tokens
    };
    expected_rows.push(("total", total));

    for (tree, json) in [(true, false), (true, true), (false, false)] {
        if !tree && group == "session" {
            continue;
        }
        let mut args = vec![
            "usage",
            "--since",
            SINCE,
            "--until",
            UNTIL,
            "--session",
            "root",
            "--by",
            group,
        ];
        if tree {
            args.push("--tree");
        }
        if json {
            args.push("--json");
        }
        if cut {
            args.extend(["--limit", "2"]);
        }
        let home_path = home.to_str().unwrap();
        let (code, stdout, stderr) = run_wing_with_env(
            &args,
            &home,
            &[
                ("HOME", home_path),
                ("USERPROFILE", home_path),
                ("NO_PROXY", "127.0.0.1"),
            ],
        )
        .await;
        assert_eq!(code, 0, "{args:?}: {stderr}\n{stdout}");
        assert!(stderr.is_empty(), "{args:?}: {stderr}");
        let requests = std::mem::take(&mut *stub.requests.lock().unwrap());
        let expected_count = if group == "session" && !json { 3 } else { 2 };
        assert_eq!(requests.len(), expected_count, "{args:?}: {requests:?}");
        assert_eq!(requests[0], "GET /api/health");
        let query = requests[1].strip_prefix("GET /api/usage?").unwrap();
        let mut actual_params: Vec<_> = url::form_urlencoded::parse(query.as_bytes()).collect();
        let mut expected_params = vec![
            ("since", SINCE),
            ("until", UNTIL),
            ("group_by", group),
            ("session_id", "root"),
        ];
        if tree {
            expected_params.push(("tree", "true"));
        }
        if ranked {
            expected_params.push(("limit", if cut { "2" } else { "20" }));
        }
        actual_params.sort_unstable();
        expected_params.sort_unstable();
        assert_eq!(
            actual_params
                .iter()
                .map(|(key, value)| (key.as_ref(), value.as_ref()))
                .collect::<Vec<_>>(),
            expected_params,
            "{args:?}"
        );
        if expected_count == 3 {
            assert_eq!(requests[2], "GET /api/session/list");
        }

        if json {
            let actual: serde_json::Value = serde_json::from_str(&stdout).unwrap();
            assert_eq!(actual, json!(report), "{args:?}");
        } else {
            let actual: Vec<_> = stdout
                .lines()
                .filter_map(|line| line.strip_prefix("┃ ")?.strip_suffix(" ┃"))
                .skip(1)
                .map(|line| {
                    let mut cells = line.split('│');
                    let key = cells.next().unwrap().trim_end();
                    let value = cells
                        .nth(value_col - 1)
                        .unwrap()
                        .trim()
                        .parse::<i64>()
                        .unwrap();
                    (key, value)
                })
                .collect();
            assert_eq!(actual, expected_rows, "{args:?}\n{stdout}");
            assert_eq!(
                stdout.lines().filter(|line| *line == MORE_TOOLS).count(),
                usize::from(cut),
                "{args:?}\n{stdout}"
            );
        }
    }
    std::fs::remove_dir_all(home).unwrap();
}

#[tokio::test]
async fn subtree_details_preserve_report_order_except_session_text() {
    check_detail(
        "tool",
        &["Write", "Read", "Bash"],
        &[("Write", 90), ("Read", 9), ("Bash", 1)],
        1,
        false,
    )
    .await;
    check_detail(
        "model",
        &["fake/Zed", "fake/Ace", "fake/Mid"],
        &[("Amber", 90), ("Zebra", 9), ("Blue", 9)],
        3,
        false,
    )
    .await;
    check_detail(
        "workspace",
        &["/zz", "/mm", "/aa"],
        &[("/zz", 90), ("/mm", 9), ("/aa", 1)],
        3,
        false,
    )
    .await;
    check_detail(
        "agent",
        &["zed", "mid", "ace"],
        &[("zed", 90), ("mid", 9), ("ace", 1)],
        3,
        false,
    )
    .await;
    check_detail(
        "origin",
        &["me", "agents"],
        &[("me", 90), ("agents", 9)],
        5,
        false,
    )
    .await;
    check_detail(
        "day",
        &[SINCE, "2026-10-02", UNTIL],
        &[(SINCE, 90), ("2026-10-02", 9), (UNTIL, 1)],
        5,
        false,
    )
    .await;
    check_detail(
        "session",
        &["child", "leaf", "root"],
        &[("root", 1), ("└─ child", 90), ("   └─ leaf", 9)],
        5,
        false,
    )
    .await;
    check_detail(
        "tool",
        &["Write", "Read"],
        &[("Write", 90), ("Read", 9)],
        1,
        true,
    )
    .await;
}
