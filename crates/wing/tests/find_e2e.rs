//! `wing find` 的 CLI 端到端：真 `wing` 二进制 + 进程内假网关（不联网、不碰用户 `~/.wing`）。
//!
//! 判据是**网关实际收到的请求**（method / path / query）与**命令的输出**（人类表 +
//! 尾部汇总 / `--json` 原样 / 退出码与 stderr），也就是调用方真正依赖的那一层：
//!
//! 1. 请求形状：`q` / `limit` / `session` 三个 query 参数，缺省 `limit=20`，不给
//!    `--session` 就不发这个键；
//! 2. 输出契约：人类表给出可直接复制的会话 id 与片段，尾部固定一句"搜了 N 个 live
//!    会话（归档不在里面）"，两种截断（命中上限 / `--limit`）各自明说；`--json` 是
//!    端点响应经镜像字段重序列化后的单行 JSON（不是手抄的子集）；
//! 3. 错误口径：本地先拦空检索词与越界 `--limit`（**不发请求**）；网关的 404 按
//!    `--session` 分成"这个会话没有 live 历史"与"它被归档了（给恢复出口）"两种说法；
//!    其它错误原样带出。
//!
//! 假网关只答 `/api/session/find`（外加 `/api/health`——每条命令启动时都会探活）。

mod common;

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use serde_json::{Value, json};
use tokio::io::AsyncWriteExt;
use tokio::net::TcpStream;

use common::e2e::{read_request, run_wing, start_fake_gateway};

/// 假网关的一次应答。
#[derive(Debug, Clone)]
struct Reply {
    status: u16,
    body: String,
}

/// 假网关的账：收到的请求（`(method, target)`）+ 下一份应答。
#[derive(Clone)]
struct Stub {
    requests: Arc<Mutex<Vec<(String, String)>>>,
    reply: Arc<Mutex<Reply>>,
}

impl Stub {
    fn new(status: u16, body: Value) -> Self {
        Self {
            requests: Arc::new(Mutex::new(Vec::new())),
            reply: Arc::new(Mutex::new(Reply {
                status,
                body: body.to_string(),
            })),
        }
    }

    fn targets(&self) -> Vec<String> {
        self.requests
            .lock()
            .unwrap()
            .iter()
            .map(|(_, target)| target.clone())
            .filter(|target| !target.starts_with("/api/health"))
            .collect()
    }
}

async fn handle_conn(mut stream: TcpStream, stub: Stub) {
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

        let reply = {
            let mut requests = stub.requests.lock().unwrap();
            requests.push((method, target.clone()));
            if path == "/api/health" {
                Reply {
                    status: 200,
                    body: json!({
                        "service": "wing-gateway",
                        "status": "ok",
                        "version": "test",
                        "uptime": 1
                    })
                    .to_string(),
                }
            } else {
                stub.reply.lock().unwrap().clone()
            }
        };
        let response = format!(
            "HTTP/1.1 {} {}\r\nContent-Type: application/json\r\n\
             Content-Length: {}\r\nConnection: keep-alive\r\n\r\n{}",
            reply.status,
            if reply.status == 200 { "OK" } else { "ERR" },
            reply.body.len(),
            reply.body
        );
        if stream.write_all(response.as_bytes()).await.is_err() {
            return;
        }
    }
}

/// 一份端点响应的样本：一个命中会话 + 两种截断都开着。
fn payload() -> Value {
    json!({
        "query": "socksio",
        "limit": 20,
        "truncated": true,
        "scanned": {
            "sessions": 12,
            "sessions_total": 260,
            "matches": 5000,
            "matched_sessions": 42,
            "skipped_lines": 0,
            "bytes": 204194605,
            "elapsed_ms": 202
        },
        "hits": [
            {
                "session_id": "20261214-231439-63c9078a",
                "name": "contract-active",
                "status": "inactive",
                "ts": "2026-12-14T23:52:01.123456",
                "role": "assistant",
                "count": 3,
                "snippet": "the socksio retry logic"
            }
        ]
    })
}

async fn start(tag: &str, status: u16, body: Value) -> (Stub, PathBuf) {
    let stub = Stub::new(status, body);
    let (home, _port) = start_fake_gateway("wing-find", tag, stub.clone(), handle_conn).await;
    (stub, home)
}

// ============================================================
// 成功路径
// ============================================================

#[tokio::test]
async fn the_human_table_carries_the_id_snippet_and_the_scope_footer() {
    let (stub, home) = start("human", 200, payload()).await;
    let (code, stdout, stderr) = run_wing(&["find", "socksio"], &home).await;

    assert_eq!(code, 0, "stderr: {stderr}");
    assert_eq!(
        stub.targets(),
        vec!["/api/session/find?q=socksio&limit=20"],
        "q 与 limit 是 query 参数；不给 --session 就不发这个键"
    );
    // 可直接复制的会话 id + 认得出来的片段。
    assert!(stdout.contains("20261214-231439-63c9078a"), "{stdout}");
    assert!(stdout.contains("the socksio retry logic"), "{stdout}");
    assert!(stdout.contains("inactive"), "{stdout}");
    assert!(stdout.contains("×3"), "{stdout}");
    // 尾部：范围那句实话 + 两种截断各自明说。
    assert!(
        stdout.contains("searched 12 live sessions (archive not included)"),
        "{stdout}"
    );
    assert!(
        stdout.contains("scan stopped at the match cap after 12/260 sessions"),
        "{stdout}"
    );
    assert!(
        stdout.contains("showing 1 of 42 matching sessions (--limit 20)"),
        "{stdout}"
    );
}

#[tokio::test]
async fn json_is_the_gateway_response_through_the_mirror() {
    let (stub, home) = start("json", 200, payload()).await;
    let (code, stdout, stderr) = run_wing(
        &[
            "find",
            "  socksio  ",
            "--limit",
            "5",
            "--session",
            "sid-1",
            "--json",
        ],
        &home,
    )
    .await;

    assert_eq!(code, 0, "stderr: {stderr}");
    assert_eq!(
        stub.targets(),
        vec!["/api/session/find?q=socksio&limit=5&session=sid-1"],
        "首尾空白先去掉；三个参数按 q / limit / session 的顺序发出"
    );
    let value: Value = serde_json::from_str(stdout.trim()).expect("单行 JSON");
    assert_eq!(value["query"], "socksio");
    assert_eq!(value["scanned"]["elapsed_ms"], 202);
    assert_eq!(value["hits"][0]["session_id"], "20261214-231439-63c9078a");
    assert_eq!(value["hits"][0]["count"], 3);
}

// ============================================================
// 本地闸门（不发请求）
// ============================================================

#[tokio::test]
async fn a_blank_query_is_rejected_before_any_request() {
    let (stub, home) = start("blank", 200, payload()).await;
    for query in ["", "   "] {
        let (code, stdout, stderr) = run_wing(&["find", query], &home).await;
        assert_eq!(code, 1, "空检索词必须失败：{stdout}");
        assert!(stderr.contains("must not be blank"), "{stderr}");
    }
    assert!(
        stub.targets().is_empty(),
        "本地闸门先拦，不发一次必然 400 的请求：{:?}",
        stub.targets()
    );
}

#[tokio::test]
async fn an_out_of_range_limit_is_rejected_before_any_request() {
    let (stub, home) = start("limit", 200, payload()).await;
    for limit in ["0", "51"] {
        let (code, _stdout, stderr) = run_wing(&["find", "x", "--limit", limit], &home).await;
        assert_eq!(code, 1, "--limit {limit} 必须被拒");
        assert!(stderr.contains("between 1 and 50"), "{stderr}");
    }
    assert!(stub.targets().is_empty(), "{:?}", stub.targets());
}

// ============================================================
// 网关错误 → 可行动的说法
// ============================================================

#[tokio::test]
async fn a_404_from_a_session_filter_points_at_wing_ps() {
    let (stub, home) = start(
        "no-history",
        404,
        json!({"error": "not_found", "detail": "session not found"}),
    )
    .await;
    let (code, _stdout, stderr) =
        run_wing(&["find", "x", "--session", "ghost-session"], &home).await;

    assert_eq!(code, 1);
    assert_eq!(
        stub.targets(),
        vec!["/api/session/find?q=x&limit=20&session=ghost-session"]
    );
    assert!(
        stderr.contains("session ghost-session has no live history to search"),
        "404 要指向可行动的出口：{stderr}"
    );
    assert!(stderr.contains("wing ps --all"), "{stderr}");
}

#[tokio::test]
async fn an_archived_session_404_gives_the_restore_hint() {
    let (_stub, home) = start(
        "archived",
        404,
        json!({"error": "session_archived", "detail": "session 'x' is archived"}),
    )
    .await;
    let (code, _stdout, stderr) = run_wing(&["find", "x", "--session", "archived-1"], &home).await;

    assert_eq!(code, 1);
    assert!(
        stderr.contains("is archived — find searches the live area only"),
        "{stderr}"
    );
    assert!(
        stderr.contains("wing archive --restore archived-1"),
        "{stderr}"
    );
}

#[tokio::test]
async fn any_other_gateway_error_is_reported_verbatim() {
    let (_stub, home) = start(
        "busy",
        503,
        json!({"error": "service_unavailable",
               "detail": "another session search is still running; retry shortly"}),
    )
    .await;
    let (code, _stdout, stderr) = run_wing(&["find", "x"], &home).await;

    assert_eq!(code, 1);
    assert!(stderr.contains("503"), "{stderr}");
    assert!(
        stderr.contains("another session search is still running"),
        "状态码与 detail 原样带出：{stderr}"
    );
    // 没给 --session 时 404 也没有"这个会话"的含义：走同一条原样带出的路。
    let (_stub, home) = start(
        "no-route",
        404,
        json!({"error": "not_found", "detail": "Not Found"}),
    )
    .await;
    let (code, _stdout, stderr) = run_wing(&["find", "x"], &home).await;
    assert_eq!(code, 1);
    assert!(stderr.contains("404"), "{stderr}");
}
