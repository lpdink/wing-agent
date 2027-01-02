//! End-to-end: `wing usage` and the `wing info` usage block, driven through the
//! real binary against a stub gateway.
//!
//! Unit tests pin the rendering; wiring is exactly what they cannot show. These
//! tests read the wire and pin what a caller depends on:
//!
//! 1. **The request path**: `/api/usage` with the query the plan resolved
//!    (`since`/`until`/`group_by`/`limit`), including "an old-by-default flag is
//!    not sent at all".
//! 2. **The output contract**: text carries a title / a heatmap row / a `TOTAL`
//!    line; `--json` is the endpoint response verbatim (no local envelope).
//! 3. **Exit codes and the gate order**: a bad `--limit` exits non-zero *before*
//!    the gateway is even probed; an unknown `--session` is the gateway's 404
//!    turned into one sentence.
//! 4. **`wing info` gains a block without changing its `--json` shape.**

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;

mod common;

use common::e2e::{RUN_TIMEOUT, read_request, run_wing, start_fake_gateway, wing_command};

const SESSION_ID: &str = "20261023-101500-abcdef01";
const UNKNOWN_ID: &str = "ghost-session";
const WATCH_DAY: &str = "2026-10-23";

// ============================================================
// Stub gateway
// ============================================================

/// One request the CLI sent, with the status the stub answered.
#[derive(Debug, Clone)]
struct Recorded {
    method: String,
    path: String,
    query: String,
    status: u16,
}

#[derive(Default)]
struct StubState {
    requests: Vec<Recorded>,
    /// `/api/usage` 回 404「未知路由」——这个假网关不提供该端点。
    usage_missing: bool,
    snapshots: Option<Snapshots>,
}

#[derive(Clone, Copy)]
enum Snapshots {
    Watch,
    Once(i64),
}

struct Stub {
    state: Arc<Mutex<StubState>>,
    home: std::path::PathBuf,
}

impl Stub {
    async fn start(tag: &str) -> Self {
        Self::start_with_snapshots(tag, None).await
    }

    async fn start_with_snapshots(tag: &str, snapshots: Option<Snapshots>) -> Self {
        let state = Arc::new(Mutex::new(StubState {
            snapshots,
            ..StubState::default()
        }));
        let (home, _port) = start_fake_gateway("wing-usage", tag, state.clone(), handle_conn).await;
        Self { state, home }
    }

    /// Requests seen so far (`/api/health` filtered out: every command probes it
    /// on startup, so it is transport noise in assertions about a command's own
    /// calls).
    fn requests(&self) -> Vec<Recorded> {
        self.state
            .lock()
            .unwrap()
            .requests
            .iter()
            .filter(|request| request.path != "/api/health")
            .cloned()
            .collect()
    }
}

async fn handle_conn(mut stream: TcpStream, state: Arc<Mutex<StubState>>) {
    let mut buf: Vec<u8> = Vec::new();
    loop {
        let Some((head, _body)) = read_request(&mut stream, &mut buf).await else {
            return;
        };
        let request_line = head.lines().next().unwrap_or("").to_string();
        let mut parts = request_line.split_whitespace();
        let method = parts.next().unwrap_or("").to_string();
        let target = parts.next().unwrap_or("").to_string();
        let path = target.split('?').next().unwrap_or("").to_string();
        let query = target
            .split_once('?')
            .map(|(_, query)| query.to_string())
            .unwrap_or_default();

        let (status, response_body) = {
            let mut guard = state.lock().unwrap();
            let response = route(&path, &query, &guard);
            guard.requests.push(Recorded {
                method,
                path,
                query,
                status: response.0,
            });
            response
        };

        let response = format!(
            "HTTP/1.1 {status} {}\r\nContent-Type: application/json\r\n\
             Content-Length: {}\r\nConnection: keep-alive\r\n\r\n{}",
            match status {
                200 => "OK",
                503 => "Service Unavailable",
                _ => "Not Found",
            },
            response_body.len(),
            response_body
        );
        if stream.write_all(response.as_bytes()).await.is_err() {
            return;
        }
    }
}

fn route(path: &str, query: &str, state: &StubState) -> (u16, String) {
    let snapshot = if matches!(path, "/api/usage" | "/api/session/list") {
        state.snapshots.map(|snapshots| match snapshots {
            Snapshots::Watch => {
                let previous = state.requests.iter().filter(|req| req.path == path).count();
                i64::try_from(previous).unwrap() + 1
            }
            Snapshots::Once(number) => number,
        })
    } else {
        None
    };
    if snapshot == Some(2) {
        return (503, json!({"detail": "synthetic unavailable"}).to_string());
    }
    match path {
        "/api/health" => (
            200,
            json!({
                "service": "wing-gateway",
                "status": "ok",
                "version": "test",
                "uptime": 1,
            })
            .to_string(),
        ),
        "/api/usage" if state.usage_missing => (
            404,
            json!({"error": "not_found", "detail": "Not Found"}).to_string(),
        ),
        "/api/usage" => {
            let params = parse_query(query);
            if params.get("session_id").map(String::as_str) == Some(UNKNOWN_ID) {
                return (
                    404,
                    json!({"error": "not_found", "detail": "session not found: 'ghost-session'"})
                        .to_string(),
                );
            }
            let group_by = params
                .get("group_by")
                .cloned()
                .unwrap_or_else(|| "day".to_string());
            (200, usage_body(&group_by, &params, snapshot))
        }
        "/api/session/info" => (200, session_info_body()),
        "/api/session/list" => {
            let sessions: Vec<_> = snapshot
                .map(|number| json!({"id": format!("task-{number}"), "status": "working"}))
                .into_iter()
                .collect();
            (200, json!({"sessions": sessions}).to_string())
        }
        _ => (
            404,
            json!({"error": "not_found", "detail": path}).to_string(),
        ),
    }
}

fn parse_query(query: &str) -> HashMap<String, String> {
    query
        .split('&')
        .filter(|pair| !pair.is_empty())
        .map(|pair| match pair.split_once('=') {
            Some((key, value)) => (key.to_string(), value.to_string()),
            None => (pair.to_string(), String::new()),
        })
        .collect()
}

/// 全部度量的全零填充 + 一组「今天很忙」的数字（值不重要，形状是契约）。
fn measures(prompt: i64, completion: i64, calls: i64) -> Value {
    json!({
        "sessions": 2,
        "user_messages": 4,
        "human_messages": 2,
        "llm_calls": calls,
        "tool_calls": 6,
        "tool_errors": 0,
        "prompt_tokens": prompt,
        "completion_tokens": completion,
        "cached_tokens": prompt,
        "llm_time_ms": 1_000,
        "tool_time_ms": 500,
    })
}

fn usage_body(group_by: &str, params: &HashMap<String, String>, snapshot: Option<i64>) -> String {
    let since = params
        .get("since")
        .cloned()
        .unwrap_or_else(|| "all".to_string());
    let until = params
        .get("until")
        .cloned()
        .unwrap_or_else(|| "2026-10-23".to_string());
    // `session` 作用域的 `totals` = 子树合计；这里只有自身一行，所以两者相等。
    let (rows, truncated, totals) = match group_by {
        "origin" => (
            vec![
                json!({"key": "me", "label": null, "parent_session_id": null,
                       "sessions": 1, "user_messages": 4, "human_messages": 3,
                       "llm_calls": 3, "tool_calls": 6, "tool_errors": 0,
                       "prompt_tokens": 1200, "completion_tokens": 10,
                       "cached_tokens": 1200, "llm_time_ms": 1000, "tool_time_ms": 500}),
                json!({"key": "agents", "label": null, "parent_session_id": null,
                       "sessions": 1, "user_messages": 0, "human_messages": 0,
                       "llm_calls": 0, "tool_calls": 0, "tool_errors": 0,
                       "prompt_tokens": 0, "completion_tokens": 0,
                       "cached_tokens": 0, "llm_time_ms": 0, "tool_time_ms": 0}),
            ],
            false,
            measures(1_700, 15, 4),
        ),
        "session" => {
            // 自身行与 `totals` 是同一个对象：这个会话没有子孙，`tree:` 行不该出现。
            let own = json!({
                "key": params.get("session_id").cloned().unwrap_or_default(),
                "label": null,
                "parent_session_id": null,
                "sessions": 1, "user_messages": 4, "human_messages": 3,
                "llm_calls": 3, "tool_calls": 6, "tool_errors": 0,
                "prompt_tokens": 1200, "completion_tokens": 10,
                "cached_tokens": 1200, "llm_time_ms": 1000, "tool_time_ms": 500,
            });
            let totals = Value::Object(
                own.as_object()
                    .unwrap()
                    .iter()
                    .filter(|(key, _)| {
                        !matches!(key.as_str(), "key" | "label" | "parent_session_id")
                    })
                    .map(|(key, value)| (key.clone(), value.clone()))
                    .collect(),
            );
            (vec![own], false, totals)
        }
        "model" => (
            vec![json!({
                "key": "gateway/deepseek-flash",
                "label": "DeepSeek-Flash",
                "parent_session_id": null,
                "sessions": 2, "user_messages": 4, "human_messages": 2,
                "llm_calls": 3, "tool_calls": 0, "tool_errors": 0,
                "prompt_tokens": 1200, "completion_tokens": 10,
                "cached_tokens": 1200, "llm_time_ms": 1000, "tool_time_ms": 0,
            })],
            false,
            measures(1_700, 15, 4),
        ),
        "day" if since == until => {
            let totals = measures(1_200, 10, snapshot.unwrap_or(3));
            let mut row = totals.clone();
            row["key"] = json!(until);
            (vec![row], false, totals)
        }
        _ => (
            vec![
                json!({"key": "2026-10-22", "label": null, "parent_session_id": null,
                       "sessions": 1, "user_messages": 1, "human_messages": 1,
                       "llm_calls": 1, "tool_calls": 2, "tool_errors": 0,
                       "prompt_tokens": 500, "completion_tokens": 5,
                       "cached_tokens": 400, "llm_time_ms": 400, "tool_time_ms": 100}),
                json!({"key": "2026-10-23", "label": null, "parent_session_id": null,
                       "sessions": 2, "user_messages": 4, "human_messages": 3,
                       "llm_calls": 3, "tool_calls": 6, "tool_errors": 0,
                       "prompt_tokens": 1200, "completion_tokens": 10,
                       "cached_tokens": 1200, "llm_time_ms": 1000, "tool_time_ms": 500}),
            ],
            false,
            measures(1_700, 15, 4),
        ),
    };
    json!({
        "range": {"since": since, "until": until, "data_since": "2026-10-20"},
        "group_by": group_by,
        "totals": totals,
        "rows": rows,
        "truncated": truncated,
    })
    .to_string()
}

fn session_info_body() -> String {
    json!({
        "model": "deepseek-flash",
        "api_url": "http://127.0.0.1:39998",
        "tools": ["Bash", "Read"],
        "total_tokens": 1234,
        "context_window_tokens": 128000,
        "thinking": false,
        "reasoning_effort": null,
        "yolo": false,
        "session_name": "usage probe",
        "status": "idle",
        "context_stats": {"message_count": 12, "total_tokens": 1234},
        "usage": {"turns": 3, "llm_calls": 5, "tool_calls": 7,
                  "user_messages": 3, "human_messages": 2, "prompt_tokens": 1200,
                  "completion_tokens": 10, "cached_tokens": 900,
                  "llm_time_ms": 1000, "tool_time_ms": 500},
    })
    .to_string()
}

// ============================================================
// Tests
// ============================================================

fn today() -> chrono::NaiveDate {
    chrono::Local::now().date_naive()
}

#[tokio::test]
async fn usage_json_is_the_endpoint_response_and_the_query_is_fixed() {
    let stub = Stub::start("json").await;
    let (code, stdout, stderr) = run_wing(&["usage", "--json", "--since", "7d"], &stub.home).await;
    assert_eq!(code, 0, "stderr: {stderr}");

    // 单个 JSON 行（`print_json_compact`）：端点响应原样，不发明本地包封。
    let value: Value = serde_json::from_str(stdout.trim()).expect("one JSON line");
    assert_eq!(value["group_by"], "day");
    assert_eq!(value["range"]["data_since"], "2026-10-20");
    assert_eq!(value["rows"][0]["key"], "2026-10-22");
    assert_eq!(value["rows"][1]["llm_calls"], 3);
    assert_eq!(value["totals"]["prompt_tokens"], 1700);

    let requests = stub.requests();
    assert_eq!(requests.len(), 1, "{requests:?}");
    assert_eq!(requests[0].method, "GET");
    assert_eq!(requests[0].path, "/api/usage");
    let today = today();
    let since = (today - chrono::Duration::days(7))
        .format("%Y-%m-%d")
        .to_string();
    assert_eq!(
        requests[0].query,
        format!(
            "since={since}&until={}&group_by=day",
            today.format("%Y-%m-%d")
        ),
        "日期由 CLI 翻译成网关本地日期，`--limit` 不出现在仪表盘请求里"
    );
}

#[tokio::test]
async fn usage_text_draws_the_dashboard() {
    let stub = Stub::start("dashboard").await;
    let (code, stdout, stderr) = run_wing(&["usage"], &stub.home).await;
    assert_eq!(code, 0, "stderr: {stderr}");

    assert!(stdout.contains("wing usage"), "{stdout}");
    assert!(stdout.contains("→"), "范围行：{stdout}");
    assert!(
        stdout.contains("less · ░ ▒ ▓ █ more"),
        "热力图图例：{stdout}"
    );
    assert!(stdout.contains("active"), "统计行：{stdout}");
    // WHO 表（含合计行）与 MODEL 表。
    assert!(stdout.contains("llm calls"), "{stdout}");
    assert!(stdout.contains("total"), "{stdout}");
    assert!(stdout.contains("DeepSeek-Flash"), "{stdout}");

    // 三次并发请求：day / origin / model(limit=5)。
    let requests = stub.requests();
    let group_bys: Vec<&str> = requests
        .iter()
        .map(|request| {
            if request.query.contains("group_by=origin") {
                "origin"
            } else if request.query.contains("group_by=model") {
                "model"
            } else {
                "day"
            }
        })
        .collect();
    assert_eq!(requests.len(), 3, "{requests:?}");
    for dim in ["day", "origin", "model"] {
        assert!(group_bys.contains(&dim), "缺 {dim}：{group_bys:?}");
    }
    let model = requests
        .iter()
        .find(|request| request.query.contains("group_by=model"))
        .expect("model query");
    assert!(
        model.query.contains("limit=5"),
        "仪表盘 MODEL 表取前 5：{model:?}"
    );
}

#[tokio::test]
async fn a_breakdown_sends_its_dimension_and_limit() {
    let stub = Stub::start("model").await;
    let (code, stdout, stderr) = run_wing(
        &["usage", "--by", "model", "--limit", "3", "--json"],
        &stub.home,
    )
    .await;
    assert_eq!(code, 0, "stderr: {stderr}");

    let requests = stub.requests();
    assert_eq!(requests.len(), 1, "{requests:?}");
    assert!(
        requests[0].query.contains("group_by=model") && requests[0].query.contains("limit=3"),
        "{requests:?}"
    );
    let value: Value = serde_json::from_str(stdout.trim()).unwrap();
    assert_eq!(value["group_by"], "model");
    assert_eq!(value["rows"][0]["label"], "DeepSeek-Flash");

    // 文本形态：MODEL 表 + TOTAL 行。
    let (code, stdout, _stderr) = run_wing(&["usage", "--by", "model"], &stub.home).await;
    assert_eq!(code, 0);
    assert!(stdout.contains("provider"), "{stdout}");
    assert!(stdout.contains("total"), "{stdout}");
}

#[tokio::test]
async fn an_unknown_session_is_one_sentence_and_a_failure() {
    let stub = Stub::start("unknown").await;
    let (code, stdout, stderr) = run_wing(&["usage", "--session", UNKNOWN_ID], &stub.home).await;
    assert_eq!(code, 1, "stdout: {stdout}");
    assert!(stderr.contains("wing usage error:"), "{stderr}");
    assert!(
        stderr.contains(&format!("session not found: {UNKNOWN_ID}")),
        "{stderr}"
    );
    // 统计不该把会话读回内存：失败的仪表盘只会重复只读查询（含判定用的无作用域探测），
    // 没有 resume / create。
    let requests = stub.requests();
    assert!(!requests.is_empty(), "{requests:?}");
    assert!(
        requests.iter().all(|request| request.path == "/api/usage"),
        "只允许只读的用量查询：{requests:?}"
    );
    assert!(
        requests
            .iter()
            .any(|request| !request.query.contains("session_id")),
        "无作用域的探测请求是「会话不存在 vs 网关太旧」的判据：{requests:?}"
    );
}

#[tokio::test]
async fn a_bad_limit_exits_before_the_gateway_is_touched() {
    let stub = Stub::start("limit").await;
    let (code, stdout, stderr) = run_wing(&["usage", "--limit", "0"], &stub.home).await;
    assert_eq!(code, 1, "stdout: {stdout}");
    assert!(
        stderr.contains("--limit must be between 1 and 200 (got 0)"),
        "{stderr}"
    );
    assert!(
        stub.requests().is_empty(),
        "闸门在连接之前：{:?}",
        stub.requests()
    );
}

#[tokio::test]
async fn a_bad_tree_without_a_session_is_gated_too() {
    let stub = Stub::start("tree").await;
    let (code, _stdout, stderr) = run_wing(&["usage", "--tree"], &stub.home).await;
    assert_eq!(code, 1);
    assert!(stderr.contains("--tree requires --session"), "{stderr}");
    assert!(stub.requests().is_empty(), "{:?}", stub.requests());
}

/// 同一个 404 在两种上下文里是两句不同的话：带 `--session` 是「会话不存在」，
/// 不带它只能说明网关没有这个路由（两者都 404 时根因仍是路由不存在）。
#[tokio::test]
async fn a_gateway_without_the_endpoint_is_named_as_missing() {
    let stub = Stub::start("stale").await;
    stub.state.lock().unwrap().usage_missing = true;

    // 带作用域也一样：无作用域的探测同样 404 → 根因是路由不存在。
    let (code, _stdout, stderr) = run_wing(&["usage", "--session", SESSION_ID], &stub.home).await;
    assert_eq!(code, 1);
    assert!(
        stderr.contains("does not serve /api/usage"),
        "带 --session 也不能误报成会话不存在：{stderr}"
    );

    let (code, _stdout, stderr) = run_wing(&["usage"], &stub.home).await;
    assert_eq!(code, 1);
    assert!(
        stderr.contains("does not serve /api/usage"),
        "路由不存在：{stderr}"
    );
    // 仪表盘三次并发查询都会撞上这个 404（第一条错误就是结论）。
    assert!(
        stub.requests().iter().all(|request| request.status == 404),
        "{:?}",
        stub.requests()
    );
}

#[tokio::test]
async fn info_gains_a_usage_block_and_keeps_its_json_shape() {
    let stub = Stub::start("info").await;
    let (code, stdout, stderr) = run_wing(&["info", SESSION_ID], &stub.home).await;
    assert_eq!(code, 0, "stderr: {stderr}");
    assert!(stdout.contains("context:"), "{stdout}");
    assert!(stdout.contains("usage:"), "{stdout}");
    // 账本（`SessionInfoResponse.usage.user_messages = 3`）优先于流水（4）：两处都在时账本说话。
    assert!(stdout.contains("messages:           3"), "{stdout}");
    assert!(
        stdout.contains("calls:              3 llm · 6 tools"),
        "{stdout}"
    );
    assert!(stdout.contains("(100.00% cached)"), "{stdout}");
    // 端点只返回了自身一行 → 没有子孙，不打 tree 行。
    assert!(!stdout.contains("tree:"), "{stdout}");

    // 那次用量查询：`since=all` + 会话作用域 + 子孙 + 上限。
    let usage = stub
        .requests()
        .into_iter()
        .find(|request| request.path == "/api/usage")
        .expect("info asks the usage endpoint");
    assert_eq!(
        usage.query,
        format!("since=all&group_by=session&session_id={SESSION_ID}&tree=true&limit=200")
    );

    // `--json` 形状不变：还是 `SessionInfoResponse`，没有本地用量块。
    let (code, stdout, _stderr) = run_wing(&["info", SESSION_ID, "--json"], &stub.home).await;
    assert_eq!(code, 0);
    let value: Value = serde_json::from_str(stdout.trim()).unwrap();
    assert_eq!(value["session_name"], "usage probe");
    assert_eq!(value["usage"]["turns"], 3);
    assert!(value.get("usage_block").is_none(), "{stdout}");
}

#[tokio::test]
async fn watch_clears_and_redraws_two_frames_for_the_same_day() {
    let stub = Stub::start("watch").await;
    let mut child = wing_command(&["usage", "-w", "--since", "today"], &stub.home)
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();

    let stdout = child.stdout.take().expect("piped stdout");
    let mut lines = BufReader::new(stdout).lines();
    let mut text = String::new();
    let mut frames = 0;
    // 用模型行标记帧末尾，today 行缺失时也能直接断言。
    tokio::time::timeout(RUN_TIMEOUT, async {
        while frames < 2 {
            let line = lines.next_line().await.unwrap().expect("watch output");
            frames += usize::from(line.contains("DeepSeek-Flash"));
            text.push_str(&line);
            text.push('\n');
        }
    })
    .await
    .expect("watch drew two frames");
    let _ = child.kill().await;
    let _ = child.wait().await;

    let requests = stub.requests();
    let requests = requests.get(..6).expect("three usage requests per frame");
    // 以首条请求为准，避免测试进程再读墙钟时碰上午夜。
    let first = parse_query(&requests[0].query);
    let date = &first["until"];
    assert!(
        chrono::NaiveDate::parse_from_str(date, "%Y-%m-%d").is_ok(),
        "{first:?}"
    );

    let clear = "\u{1b}[2J\u{1b}[H";
    let mut frames = text
        .strip_prefix(clear)
        .expect("clear before the first frame")
        .split(clear);
    let (frame_requests, _) = requests.as_chunks::<3>();
    for queries in frame_requests {
        let mut dims = Vec::new();
        for request in queries {
            assert_eq!(request.path, "/api/usage");
            let mut params = parse_query(&request.query);
            assert_eq!(&params["since"], date, "{request:?}");
            assert_eq!(&params["until"], date, "{request:?}");
            dims.push(params.remove("group_by").unwrap());
        }
        dims.sort_unstable();
        assert_eq!(dims, ["day", "model", "origin"]);

        let frame = frames.next().expect("clear before each frame");
        let title = frame.lines().next().expect("frame title");
        assert!(title.starts_with("wing usage"), "{title:?}");
        assert!(title.contains(&format!("{date} → {date}")), "{title}");
        assert!(
            frame.contains("1 active day · streak 1 · longest 1"),
            "{frame}"
        );
        assert!(
            frame
                .lines()
                .any(|line| line.trim_start().starts_with("today   4 messages")),
            "{frame}"
        );
    }
}

#[tokio::test]
async fn ps_watch_clears_before_drawing_text() {
    use std::process::Stdio;
    use wing::cmd::ps::{TableMode, run_ps};

    const WATCH_CHILD: &str = "WING_TEST_PS_TEXT_WATCH_CHILD";
    if std::env::var_os(WATCH_CHILD).is_some() {
        let mut stop = tokio::io::stdin();
        tokio::select! {
            result = stop.read_u8() => assert_eq!(result.unwrap_err().kind(), std::io::ErrorKind::UnexpectedEof),
            code = run_ps(false, &[], None, TableMode::Level, false, true) => panic!("watch exited: {code:?}"),
        }
        return;
    }

    // End the watch by dropping its future so the test process can flush coverage.
    let stub = Stub::start("ps-text-watch").await;
    let mut child = tokio::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "ps_watch_clears_before_drawing_text",
            "--nocapture",
        ])
        .env(WATCH_CHILD, "1")
        .env("HOME", &stub.home)
        .env("WING_HOME", &stub.home)
        .env_remove("WING_SESSION_ID")
        .env_remove("RUST_LOG")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    let frame = tokio::time::timeout(RUN_TIMEOUT, async {
        while let Some(line) = lines.next_line().await.unwrap() {
            if line.contains("No sessions found.") {
                return Some(line);
            }
        }
        None
    })
    .await;
    drop(child.stdin.take());
    let output = tokio::time::timeout(RUN_TIMEOUT, child.wait_with_output())
        .await
        .expect("text watch test did not stop")
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    let frame = frame.expect("text watch timed out").expect("no text frame");
    assert!(
        frame.ends_with("\x1b[2J\x1b[HNo sessions found."),
        "{frame:?}"
    );
}

#[tokio::test]
async fn ps_watch_json_recovers_with_one_snapshot_per_success() {
    let args = ["ps", "--json"];
    let (snapshots, requests) = watch_json(&args, "-w").await;
    for (snapshot, number) in snapshots.iter().zip([1, 3]) {
        let sessions = snapshot.as_array().expect("a complete session array");
        assert_eq!(sessions.len(), 1, "{snapshot}");
        assert_eq!(sessions[0]["id"], format!("task-{number}"));
    }
    assert!(
        requests
            .iter()
            .all(|request| request.path == "/api/session/list")
    );
}

#[tokio::test]
async fn usage_watch_json_recovers_with_one_snapshot_per_success() {
    let args = [
        "usage", "--json", "--since", WATCH_DAY, "--until", WATCH_DAY,
    ];
    let (snapshots, requests) = watch_json(&args, "--watch").await;
    for (snapshot, number) in snapshots.iter().zip([1, 3]) {
        assert!(snapshot.is_object(), "{snapshot}");
        assert_eq!(snapshot["totals"]["llm_calls"], number);
        assert_eq!(snapshot["rows"][0]["llm_calls"], number);
    }
    for request in requests {
        assert_eq!(request.path, "/api/usage");
        assert_eq!(
            parse_query(&request.query),
            parse_query(&format!("since={WATCH_DAY}&until={WATCH_DAY}&group_by=day")),
        );
    }
}

async fn watch_json(args: &[&str], flag: &str) -> (Vec<Value>, Vec<Recorded>) {
    let name = args[0];
    let stub =
        Stub::start_with_snapshots(&format!("{name}-json-watch"), Some(Snapshots::Watch)).await;
    let mut watch_args = args.to_vec();
    watch_args.push(flag);
    let mut child = wing_command(&watch_args, &stub.home).spawn().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().expect("piped stdout"));
    let mut raw = Vec::new();
    let captured = tokio::time::timeout(RUN_TIMEOUT, async {
        for _ in 0..2 {
            if stdout.read_until(b'\n', &mut raw).await? == 0 {
                break;
            }
        }
        Ok::<(), std::io::Error>(())
    })
    .await;
    child.kill().await.expect("stop the watch process");
    let output = child
        .wait_with_output()
        .await
        .expect("collect watch stderr");
    stdout.read_to_end(&mut raw).await.unwrap();
    let stderr = String::from_utf8(output.stderr).unwrap();
    captured
        .unwrap_or_else(|_| panic!("{name} watch timed out: {raw:?}, stderr: {stderr:?}"))
        .expect("read watch stdout");

    let requests = stub.requests();
    let statuses: Vec<_> = requests.iter().map(|request| request.status).collect();
    assert_eq!(statuses, [200, 503, 200], "{requests:?}");
    assert_eq!(stderr.lines().count(), 1, "{stderr:?}");
    assert!(
        stderr.starts_with(&format!("wing {name} error: ")),
        "{stderr:?}"
    );
    assert!(stderr.contains("503"), "{stderr:?}");

    let mut singles = Vec::new();
    for number in [1, 3] {
        let single = Stub::start_with_snapshots(
            &format!("{name}-json-once-{number}"),
            Some(Snapshots::Once(number)),
        )
        .await;
        let (code, stdout, stderr) = run_wing(args, &single.home).await;
        assert_eq!(code, 0, "{stderr}");
        assert!(stderr.is_empty(), "{stderr:?}");
        singles.extend(json_lines(stdout.as_bytes(), 1));
    }
    let snapshots = json_lines(&raw, 2);
    assert_eq!(snapshots, singles);
    (snapshots, requests)
}

fn json_lines(raw: &[u8], count: usize) -> Vec<Value> {
    let lines: Vec<_> = raw.split_inclusive(|&byte| byte == b'\n').collect();
    let text = String::from_utf8_lossy(raw);
    assert_eq!(lines.len(), count, "{text:?}");
    assert!(raw.ends_with(b"\n"), "{text:?}");
    let values = lines
        .into_iter()
        .map(serde_json::from_slice)
        .collect::<Result<_, _>>()
        .unwrap_or_else(|err| panic!("invalid raw JSON snapshot: {err}: {text:?}"));
    assert!(!raw.contains(&0x1b), "{text:?}");
    values
}
