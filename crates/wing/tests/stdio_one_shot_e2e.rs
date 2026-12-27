//! End-to-end: `wing -p` 一次性 stdio 的收口契约（真二进制 + 假网关）。
//!
//! 覆盖 issue #246 的 `error` + `done`，以及首条 prompt 获确认后、收到终态前断流。
//! 使用真实 `CARGO_BIN_EXE_wing`、回环 HTTP/WS 假网关和独立 `$WING_HOME`。
//! 假网关回写发送确认后才推送本轮帧，测试同时核对订阅顺序和请求次数。

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use futures_util::SinkExt as _;
use serde_json::{Value, json};
use tokio::net::TcpStream;
use tokio::sync::Notify;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::protocol::{CloseFrame, frame::coding::CloseCode};

mod common;

use common::e2e::{
    ScriptedEvents, assert_live_subscription, is_websocket_upgrade, read_request, request_path,
    run_wing, send_connected, send_json, send_json_with_status, start_fake_gateway,
    upgrade_websocket, wait_for_ws_disconnect,
};

const SESSION_ID: &str = "20260101-000000-one-shot";
const TURN_KINDS: &[&str] = &[
    "turn_started",
    "error",
    "done",
    "interrupted",
    "turn_result",
];
const STREAM_KINDS: &[&str] = &[
    "turn_started",
    "error",
    "done",
    "interrupted",
    "turn_result",
    "session_init",
    "assistant_turn",
    "tool_result_turn",
];
const PARTIAL_KINDS: &[&str] = &[
    "turn_started",
    "error",
    "done",
    "interrupted",
    "turn_result",
    "session_init",
    "assistant_turn",
    "tool_result_turn",
    "text",
    "reasoning",
    "tool_call_stream",
];
const CLOSE_REASON: &str = "p18-close";
const SUBSCRIPTION_ERROR: &str = "unknown event kind: turn_reslt";

/// 假网关在这一轮里报的错误原文（`_run` 兜底路径上的 `error` 事件）。
const ERROR_MESSAGE: &str = "处理消息失败：异常：RuntimeError: boom";

// ============================================================
// 假网关：一条连接一次 WS 握手 + 一段脚本化帧
// ============================================================

/// WS 帧脚本：收到 prompt 后按顺序推出去的帧
/// （帧序取真实后端形状，见各脚本的注释）。
type Script = fn() -> Vec<Value>;

/// 事件公共字段（假网关不区分请求，`request_id` 只是占位）。
fn meta(kind: &str) -> Value {
    json!({
        "type": kind,
        "session_id": SESSION_ID,
        "created_at": "2026-01-01T00:00:00",
        "request_id": "fake",
    })
}

fn turn_started() -> Value {
    meta("turn_started")
}

fn done() -> Value {
    meta("done")
}

fn turn_result(subtype: &str, is_error: bool) -> Value {
    let mut value = json!({
        "type": "turn_result",
        "uuid": "r-1",
        "subtype": subtype,
        "is_error": is_error,
        "num_turns": 1,
        "duration_ms": 5,
        "session_id": SESSION_ID,
        "created_at": "2026-01-01T00:00:00",
        "request_id": "fake",
    });
    if is_error {
        value["errors"] = json!([ERROR_MESSAGE]);
    } else {
        value["result"] = json!("hello there");
    }
    value
}

fn backend_error() -> Value {
    let mut error = meta("error");
    error["message"] = json!(ERROR_MESSAGE);
    error
}

/// issue #246 的形状：`turn_started → error → done`（没有 `turn_result`）。
fn script_error_then_done() -> Vec<Value> {
    vec![turn_started(), backend_error(), done()]
}

fn text_delta() -> Value {
    let mut text = meta("text");
    text["content"] = json!("abc");
    text
}

/// 连 `error` 都没有：`done` 是唯一的收口信号。
fn script_done_only() -> Vec<Value> {
    vec![turn_started(), done()]
}

/// 正常轮的后端帧序：`turn_result → done`（`done` 不得再补第二条帧）。
fn script_success_then_done() -> Vec<Value> {
    vec![turn_started(), turn_result("success", false), done()]
}

#[derive(Clone, Copy)]
enum End {
    WaitForClient,
    Close(CloseCode),
    DropConnection,
}

struct FakeGateway {
    script: Script,
    end: End,
    reject_subscription: bool,
    requests: Mutex<Requests>,
    prompt_received: Notify,
}

#[derive(Default)]
struct Requests {
    subscriptions: Vec<Value>,
    sends: usize,
    sent_before_subscribe: bool,
    websocket_upgrades: usize,
    unexpected_paths: Vec<String>,
}

async fn handle_conn(mut stream: TcpStream, gateway: Arc<FakeGateway>) {
    let mut buf: Vec<u8> = Vec::new();
    loop {
        let Some((head, body)) = read_request(&mut stream, &mut buf).await else {
            return;
        };
        let path = request_path(&head);
        if path == "/ws" && is_websocket_upgrade(&head) {
            gateway.requests.lock().unwrap().websocket_upgrades += 1;
            let Ok(mut ws) = upgrade_websocket(stream, &head).await else {
                return;
            };
            if send_connected(&mut ws, "fake").await.is_err() {
                return;
            }
            gateway.prompt_received.notified().await;
            let subscription = gateway
                .requests
                .lock()
                .unwrap()
                .subscriptions
                .last()
                .cloned();
            let mut events = ScriptedEvents {
                ws: &mut ws,
                subscription: subscription.as_ref(),
            };
            for frame in (gateway.script)() {
                if events.send(frame).await.is_err() {
                    return;
                }
            }
            match gateway.end {
                End::WaitForClient => wait_for_ws_disconnect(ws).await,
                End::Close(code) => {
                    let _ = ws
                        .send(Message::Close(Some(CloseFrame {
                            code,
                            reason: CLOSE_REASON.into(),
                        })))
                        .await;
                }
                End::DropConnection => {}
            }
            return;
        }

        let payload = match path {
            "/api/health" => {
                r#"{"service":"wing-gateway","status":"ok","version":"test","uptime":1}"#
                    .to_string()
            }
            "/api/session/create" => format!(
                r#"{{"session_id":"{SESSION_ID}","template_name":"default","workspace":null,"backend":"memory"}}"#
            ),
            // 预检读的配置状态（最新网关恒提供它）。
            "/api/settings/status" => {
                r#"{"valid":true,"setup_mode":false,"problems":[],"fingerprint":"fp-1"}"#
                    .to_string()
            }
            "/api/session/subscribe" => {
                let subscription = serde_json::from_slice(&body).unwrap_or_default();
                gateway
                    .requests
                    .lock()
                    .unwrap()
                    .subscriptions
                    .push(subscription);
                if gateway.reject_subscription {
                    let payload = json!({"detail": SUBSCRIPTION_ERROR}).to_string();
                    if send_json_with_status(&mut stream, "400 Bad Request", &payload)
                        .await
                        .is_err()
                    {
                        return;
                    }
                    continue;
                }
                r#"{"ok":true}"#.to_string()
            }
            "/api/session/send" => {
                {
                    let mut requests = gateway.requests.lock().unwrap();
                    requests.sends += 1;
                    requests.sent_before_subscribe |= requests.subscriptions.is_empty();
                }
                r#"{"ok":true,"request_id":"fake-req"}"#.to_string()
            }
            _ => {
                gateway
                    .requests
                    .lock()
                    .unwrap()
                    .unexpected_paths
                    .push(path.to_owned());
                r#"{"ok":true,"request_id":"fake-req"}"#.to_string()
            }
        };
        if send_json(&mut stream, &payload).await.is_err() {
            return;
        }
        if path == "/api/session/send" {
            gateway.prompt_received.notify_one();
        }
    }
}

async fn start_gateway(
    script: Script,
    end: End,
    tag: &str,
    reject_subscription: bool,
) -> (PathBuf, Arc<FakeGateway>) {
    let gateway = Arc::new(FakeGateway {
        script,
        end,
        reject_subscription,
        requests: Mutex::default(),
        prompt_received: Notify::new(),
    });
    let (home, _) =
        start_fake_gateway("wing-one-shot", tag, Arc::clone(&gateway), handle_conn).await;
    (home, gateway)
}

async fn run(
    script: Script,
    tag: &str,
    args: &[&str],
    expected_kinds: Option<&[&str]>,
) -> (i32, String, String) {
    run_with_end(script, End::WaitForClient, tag, args, expected_kinds).await
}

async fn run_with_end(
    script: Script,
    end: End,
    tag: &str,
    args: &[&str],
    expected_kinds: Option<&[&str]>,
) -> (i32, String, String) {
    let (home, gateway) = start_gateway(script, end, tag, false).await;
    let output = run_wing(args, &home).await;
    let _ = std::fs::remove_dir_all(home);
    let requests = gateway.requests.lock().unwrap();
    assert_eq!(requests.sends, 1, "expected one prompt request");
    assert_eq!(requests.websocket_upgrades, 1, "unexpected WS reconnect");
    assert!(
        requests.unexpected_paths.is_empty(),
        "unexpected requests: {:?}",
        requests.unexpected_paths
    );
    assert!(
        !requests.sent_before_subscribe,
        "prompt arrived before subscribe"
    );
    if let Some(kinds) = expected_kinds {
        assert_live_subscription(&requests.subscriptions, SESSION_ID, kinds);
    }
    output
}

/// stdout 的完整帧（按顺序；空行忽略）。
fn frames(stdout: &str) -> Vec<Value> {
    stdout
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| serde_json::from_str(line).unwrap_or_else(|e| panic!("{e}: {line}")))
        .collect()
}

// ============================================================
// issue #246：没有 turn_result 的收口
// ============================================================

/// `--output-format stream-json`（SDK 的真实形状）：退出码 1 + 一条失败终态帧。
#[tokio::test]
async fn stream_json_exits_after_error_and_done_without_a_turn_result() {
    let (code, stdout, stderr) = run(
        script_error_then_done,
        "stream-json",
        &["-p", "hello", "--output-format", "stream-json"],
        None,
    )
    .await;

    assert_eq!(
        code, 1,
        "后端没能完成这一轮：退出码必须非 0\nstderr: {stderr}"
    );
    let frames = frames(&stdout);
    assert_eq!(frames.len(), 1, "一条终态帧：{stdout}");
    assert_eq!(frames[0]["type"], "result");
    assert_eq!(frames[0]["subtype"], "error_during_execution");
    assert_eq!(frames[0]["is_error"], true);
    assert_eq!(
        frames[0]["errors"],
        json!([ERROR_MESSAGE]),
        "后端错误原文必须进帧"
    );
    assert!(frames[0].get("result").is_none(), "{}", frames[0]);
    assert_eq!(frames[0]["session_id"], SESSION_ID);
}

/// `--output-format json`：契约仍是「单个 result 对象」。
#[tokio::test]
async fn json_exits_after_error_and_done_without_a_turn_result() {
    let (code, stdout, stderr) = run(
        script_error_then_done,
        "json",
        &["-p", "hello", "--output-format", "json"],
        Some(TURN_KINDS),
    )
    .await;

    assert_eq!(code, 1, "stderr: {stderr}");
    let frames = frames(&stdout);
    assert_eq!(frames.len(), 1, "json 模式只出一条：{stdout}");
    assert_eq!(frames[0]["type"], "result");
    assert_eq!(frames[0]["subtype"], "error_during_execution");
    assert_eq!(frames[0]["errors"], json!([ERROR_MESSAGE]));
}

/// 默认 text 模式：错误文本走 stderr，stdout 一个字节都不写。
#[tokio::test]
async fn text_exits_after_error_and_done_and_keeps_stdout_clean() {
    let (code, stdout, stderr) = run(
        script_error_then_done,
        "text",
        &["-p", "hello"],
        Some(TURN_KINDS),
    )
    .await;

    assert_eq!(code, 1, "stderr: {stderr}");
    assert_eq!(stdout, "", "stdout 是协议通道：错误文本只进 stderr");
    assert!(
        stderr.contains(ERROR_MESSAGE),
        "错误原文必须在 stderr 上可诊断: {stderr}"
    );
    assert!(stderr.contains("Error: "), "stderr: {stderr}");
}

#[tokio::test]
async fn subscription_rejection_exits_before_sending_the_prompt() {
    let (home, gateway) = start_gateway(Vec::new, End::WaitForClient, "subscribe-400", true).await;
    let (code, stdout, stderr) = run_wing(&["-p", "hello"], &home).await;
    let _ = std::fs::remove_dir_all(home);

    assert_eq!(code, 1, "stderr: {stderr}");
    assert_eq!(stdout, "");
    assert!(
        stderr.contains("Failed to subscribe to session"),
        "{stderr}"
    );
    assert!(stderr.contains(SUBSCRIPTION_ERROR), "{stderr}");
    let requests = gateway.requests.lock().unwrap();
    assert_live_subscription(&requests.subscriptions, SESSION_ID, TURN_KINDS);
    assert_eq!(requests.sends, 0);
}

/// 兜底文案：本轮连 `error` 事件都没有时，stderr 仍要说清「没有终态帧」。
#[tokio::test]
async fn text_reports_the_missing_terminal_frame_when_no_error_preceded_done() {
    let (code, stdout, stderr) = run(script_done_only, "no-error", &["-p", "hello"], None).await;

    assert_eq!(code, 1, "stderr: {stderr}");
    assert_eq!(stdout, "");
    assert!(
        stderr.contains("without a terminal frame"),
        "兜底文案要说清这一轮没有终态帧: {stderr}"
    );
}

// ============================================================
// 正常路径：逐字节不变
// ============================================================

/// 成功轮：`turn_result` 收口 → 退出码 0，且只产出一条 `result` 帧。
///
/// 脚本里 `turn_result` 之后还有一条 `done`，但它**不会被消费**——一次性流程在
/// `turn_result` 处就退出了。这条用例因此钉的是「成功轮的退出点与帧数不变」；
/// 「`done` 不补第二条帧」由渲染层的 `done_after_a_terminal_frame_is_a_no_op` 与
/// 常驻 e2e 钉住。
#[tokio::test]
async fn json_success_emits_a_single_result_frame_before_the_trailing_done() {
    let (code, stdout, stderr) = run(
        script_success_then_done,
        "success",
        &["-p", "hello", "--output-format", "json"],
        None,
    )
    .await;

    assert_eq!(code, 0, "成功轮：退出码 0\nstderr: {stderr}");
    let frames = frames(&stdout);
    assert_eq!(frames.len(), 1, "json 模式一条 result：{stdout}");
    assert_eq!(frames[0]["subtype"], "success");
    assert_eq!(frames[0]["result"], "hello there");
}

// ============================================================
// 帧口的失败契约：下游关掉 stdout
// ============================================================

/// `StdoutSink` 的那条路（stdio 帧口）与 CLI 的 `println!` 同款：读端一走，进程
/// 安静地死于 SIGPIPE（141），不是「failed printing to stdout」的 panic。
///
/// 读端在 spawn 之前就关掉，所以第一帧的写必定 EPIPE —— 断言不依赖帧序，也不依赖
/// 假网关推完脚本。
#[cfg(unix)]
#[tokio::test]
async fn stdio_frames_die_with_sigpipe_when_the_reader_leaves() {
    use std::os::unix::process::ExitStatusExt;

    use common::e2e::{RUN_TIMEOUT, closed_stdout, wing_command};

    let (home, _) = start_gateway(
        script_success_then_done,
        End::WaitForClient,
        "closed-stdout",
        false,
    )
    .await;
    let child = wing_command(&["-p", "hello", "--output-format", "stream-json"], &home)
        .stdout(closed_stdout())
        .spawn()
        .unwrap();

    let output = tokio::time::timeout(RUN_TIMEOUT, child.wait_with_output())
        .await
        .expect("the stdio front end kept running with an unwritable stdout")
        .unwrap();

    let _ = std::fs::remove_dir_all(home);

    assert_eq!(
        output.status.signal(),
        Some(libc::SIGPIPE),
        "expected a SIGPIPE death (shell sees 141), got {:?}",
        output.status
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !stderr.contains("panicked") && !stderr.contains("failed printing to stdout"),
        "the sink must not turn a closed pipe into a panic: {stderr:?}"
    );
}

const JSON_ARGS: &[&str] = &["-p", "hello", "--output-format", "json"];
const STREAM_ARGS: &[&str] = &["-p", "hello", "--output-format", "stream-json"];
const PARTIAL_ARGS: &[&str] = &[
    "-p",
    "hello",
    "--output-format",
    "stream-json",
    "--include-partial-messages",
];

fn assert_disconnect_diagnostic(diagnostic: &str, close_code: Option<u16>) {
    assert!(
        diagnostic.contains("closed before the turn result"),
        "{diagnostic}"
    );
    assert!(
        diagnostic.contains("remote execution result is unknown"),
        "{diagnostic}"
    );
    if let Some(code) = close_code {
        assert!(diagnostic.contains(&format!("code={code}")), "{diagnostic}");
        assert!(diagnostic.contains(CLOSE_REASON), "{diagnostic}");
    }
}

fn assert_failure_result(result: &Value) {
    assert_eq!(result["type"], "result");
    assert_eq!(result["subtype"], "error_during_execution");
    assert_eq!(result["is_error"], true);
    assert_eq!(result["session_id"], SESSION_ID);
    assert!(
        result["uuid"].as_str().is_some_and(|uuid| !uuid.is_empty()),
        "{result}"
    );
    assert!(result.get("result").is_none(), "{result}");
}

fn assert_disconnect_result(result: &Value, backend_error: Option<&str>, close_code: Option<u16>) {
    assert_failure_result(result);
    assert!(result.get("terminal_reason").is_none(), "{result}");
    let errors: Vec<String> = serde_json::from_value(result["errors"].clone()).unwrap();
    assert_eq!(
        errors.len(),
        1 + usize::from(backend_error.is_some()),
        "{result}"
    );
    assert_disconnect_diagnostic(&errors[0], close_code);
    if let Some(error) = backend_error {
        assert_eq!(errors[1], error);
    }
}

fn assert_partial_sequence(stdout: &str) -> Vec<Value> {
    let frames = frames(stdout);
    assert_eq!(frames.len(), 7, "{stdout}");
    for (frame, kind) in frames[..6].iter().zip([
        "message_start",
        "content_block_start",
        "content_block_delta",
        "content_block_stop",
        "message_delta",
        "message_stop",
    ]) {
        assert_eq!(frame["type"], "stream_event", "{frame}");
        assert_eq!(frame["event"]["type"], kind, "{frame}");
    }
    assert_eq!(frames[2]["event"]["delta"]["text"], "abc");
    frames
}

#[tokio::test]
async fn disconnect_reports_backend_error_and_close_in_text_mode() {
    let (code, stdout, stderr) = run_with_end(
        || vec![turn_started(), backend_error()],
        End::Close(CloseCode::Error),
        "disconnect-text",
        &["-p", "hello", "--output-format", "text"],
        Some(TURN_KINDS),
    )
    .await;
    assert_eq!(code, 1, "{stderr}");
    assert_eq!(stdout, "");
    assert!(
        stderr.contains(&format!("session_id: {SESSION_ID}")),
        "{stderr}"
    );
    assert!(stderr.contains(ERROR_MESSAGE), "{stderr}");
    assert_disconnect_diagnostic(&stderr, Some(1011));
}

#[tokio::test]
async fn disconnect_reports_backend_error_and_close_in_json_mode() {
    let (code, stdout, stderr) = run_with_end(
        || vec![turn_started(), backend_error()],
        End::Close(CloseCode::Error),
        "disconnect-json",
        JSON_ARGS,
        Some(TURN_KINDS),
    )
    .await;
    assert_eq!(code, 1, "{stderr}");
    let result = serde_json::from_str(&stdout).unwrap_or_else(|err| panic!("{err}: {stdout:?}"));
    assert_disconnect_result(&result, Some(ERROR_MESSAGE), Some(1011));
}

#[tokio::test]
async fn disconnect_reports_backend_error_and_close_in_stream_json_mode() {
    let (code, stdout, stderr) = run_with_end(
        || vec![turn_started(), backend_error()],
        End::Close(CloseCode::Error),
        "disconnect-stream-json",
        STREAM_ARGS,
        Some(STREAM_KINDS),
    )
    .await;
    assert_eq!(code, 1, "{stderr}");
    let frames = frames(&stdout);
    assert_eq!(frames.len(), 1, "{stdout}");
    assert_disconnect_result(&frames[0], Some(ERROR_MESSAGE), Some(1011));
}

#[tokio::test]
async fn disconnect_after_partial_text_closes_the_stream_before_reporting_failure() {
    let (code, stdout, stderr) = run_with_end(
        || vec![turn_started(), text_delta(), backend_error()],
        End::Close(CloseCode::Error),
        "disconnect-partial",
        PARTIAL_ARGS,
        Some(PARTIAL_KINDS),
    )
    .await;
    assert_eq!(code, 1, "{stderr}");
    let frames = assert_partial_sequence(&stdout);
    assert_disconnect_result(&frames[6], Some(ERROR_MESSAGE), Some(1011));
}

#[tokio::test]
async fn disconnect_before_turn_started_still_reports_a_result() {
    let (code, stdout, stderr) = run_with_end(
        Vec::new,
        End::Close(CloseCode::Error),
        "disconnect-before-start",
        JSON_ARGS,
        Some(TURN_KINDS),
    )
    .await;
    assert_eq!(code, 1, "{stderr}");
    let result = serde_json::from_str(&stdout).unwrap_or_else(|err| panic!("{err}: {stdout:?}"));
    assert_disconnect_result(&result, None, Some(1011));
}

#[tokio::test]
async fn normal_close_code_still_leaves_the_turn_result_unknown() {
    let (code, stdout, stderr) = run_with_end(
        || vec![turn_started()],
        End::Close(CloseCode::Normal),
        "disconnect-normal-code",
        JSON_ARGS,
        Some(TURN_KINDS),
    )
    .await;
    assert_eq!(code, 1, "{stderr}");
    let result = serde_json::from_str(&stdout).unwrap_or_else(|err| panic!("{err}: {stdout:?}"));
    assert_disconnect_result(&result, None, Some(1000));
}

#[tokio::test]
async fn tcp_disconnect_without_close_frame_still_closes_the_partial_message() {
    let (code, stdout, stderr) = run_with_end(
        || vec![turn_started(), text_delta()],
        End::DropConnection,
        "disconnect-tcp",
        PARTIAL_ARGS,
        Some(PARTIAL_KINDS),
    )
    .await;
    assert_eq!(code, 1, "{stderr}");
    let frames = assert_partial_sequence(&stdout);
    assert_disconnect_result(&frames[6], None, None);
    let diagnostic = frames[6]["errors"][0].as_str().unwrap();
    assert!(
        diagnostic.contains("closed before the turn result: read error:")
            || diagnostic.contains("closed before the turn result: gateway closed the connection"),
        "missing transport-level reason: {diagnostic}"
    );
}

#[tokio::test]
async fn done_before_disconnect_keeps_the_backend_failure_result() {
    let (code, stdout, stderr) = run_with_end(
        || vec![turn_started(), text_delta(), backend_error(), done()],
        End::Close(CloseCode::Error),
        "done-before-disconnect",
        PARTIAL_ARGS,
        Some(PARTIAL_KINDS),
    )
    .await;
    assert_eq!(code, 1, "{stderr}");
    let frames = assert_partial_sequence(&stdout);
    assert_failure_result(&frames[6]);
    assert_eq!(frames[6]["errors"], json!([ERROR_MESSAGE]));
    assert!(frames[6].get("terminal_reason").is_none());
}

#[tokio::test]
async fn success_before_disconnect_keeps_the_successful_turn_result() {
    let (code, stdout, stderr) = run_with_end(
        || vec![turn_started(), turn_result("success", false)],
        End::Close(CloseCode::Error),
        "success-before-disconnect",
        JSON_ARGS,
        Some(TURN_KINDS),
    )
    .await;
    assert_eq!(code, 0, "{stderr}");
    let result: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(result["type"], "result");
    assert_eq!(result["subtype"], "success");
    assert_eq!(result["is_error"], false);
    assert_eq!(result["result"], "hello there");
}

#[tokio::test]
async fn interruption_before_disconnect_keeps_the_interrupt_result() {
    let (code, stdout, stderr) = run_with_end(
        || {
            let mut interrupted = meta("interrupted");
            interrupted["dropped_request_ids"] = json!([]);
            vec![turn_started(), interrupted]
        },
        End::Close(CloseCode::Error),
        "interruption-before-disconnect",
        JSON_ARGS,
        Some(TURN_KINDS),
    )
    .await;
    assert_eq!(code, 0, "{stderr}");
    let result = serde_json::from_str(&stdout).unwrap();
    assert_failure_result(&result);
    assert_eq!(result["terminal_reason"], "aborted_streaming");
    assert_eq!(result["errors"], json!(["Interrupted by user"]));
}
