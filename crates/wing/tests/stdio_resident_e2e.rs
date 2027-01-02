//! End-to-end: 常驻 stdio（`--input-format stream-json --output-format stream-json`）。
//!
//! 与 `wait_fail_fast_e2e.rs` 同一套 harness 思路：真实 `CARGO_BIN_EXE_wing`
//! 二进制 + 进程内最小 HTTP/1.1 + WS 假网关 + 假 `$WING_HOME`（网关指到假端口，
//! 不碰任何真实环境）。覆盖常驻语义的四个形状：
//!
//! - 多轮：两轮各有 result、顺序正确、两条之间进程不退出；
//! - EOF 收尾：空闲 EOF 立即退（退出码 = 最后一轮结果）；在途轮等其终态后才退
//!   （迟到的 result 仍然产出）；
//! - 中断形状（CloudCLI）：`control_request{interrupt}` → 假网关回 `interrupted`
//!   → 前端补合成终态帧 + `control_response` 应答 → 关 stdin 后退出；
//! - 轮中消息：turn 未结束时再投 `user` → 转发到 `POST /api/session/send`；
//! - 退出码：最后一轮结果说了算（先失败后成功 = 0；最后一轮失败 ≠ 0）。

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::StreamExt;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;
use tokio::sync::{Notify, mpsc};
use tokio_tungstenite::WebSocketStream;

mod common;

use common::e2e::{
    ScriptedEvents, assert_live_subscription, is_websocket_upgrade, read_request, request_path,
    send_connected, send_json, start_fake_gateway, upgrade_websocket, wing_command,
};

const SESSION_ID: &str = "20260101-000000-resident";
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

/// 单条 stdout 帧 / 进程退出的等待上限（远小于 CI 超时，失败时快速失败）。
const READ_TIMEOUT: Duration = Duration::from_secs(30);
const EXIT_TIMEOUT: Duration = Duration::from_secs(30);
const STDIN_READ_ERROR: &str = "failed to read stdin";

// ============================================================
// 假网关：场景与共享状态
// ============================================================

/// HTTP 侧 → WS 侧的推进信号。
enum HttpEvent {
    /// 收到第 `seq` 条（1 起）`POST /api/session/send`。
    Send {
        seq: usize,
    },
    /// 收到 `POST /api/session/interrupt`。
    Interrupt,
    FinishFirstTurn,
}

/// 假网关的事件脚本。
#[derive(Clone, Copy, Debug)]
enum Scenario {
    /// 每收到一条 send 就推一轮（turn_started → assistant → result），
    /// result 文本 = `turn-{seq}`。
    Turns,
    /// 第一条 send 正常，第二条等待测试放行后返回 HTTP 500。
    RejectSecondSend,
    /// 第一条 send 先推 turn_started + assistant，收到放行信号再推 result。
    HoldFirstTurn,
    /// 第一条 send：只推 turn_started + assistant；收到 interrupt 后推
    /// `interrupted`（不推 turn_result——被打断的轮次后端不发终态帧）。
    Interrupt,
    /// 第一条 send：推 turn_started + assistant；收到第二条 send 后推第一轮
    /// 的 result（用它断言「轮中消息被转发」）。
    InTurnForward,
    /// 第一条 send：失败轮；第二条：成功轮。
    ErrorThenSuccess,
    /// 单轮失败。
    ErrorTurn,
    /// 一条带流式增量的消息：turn_started → reasoning/text/tool_use 增量 →
    /// 快照 → tool result → result（`--include-partial-messages` 的 e2e 素材）。
    StreamingTurn,
}

struct FakeGateway {
    scenario: Scenario,
    /// 每条 `POST /api/session/send` 的正文（按到达顺序）。
    sends: Mutex<Vec<String>>,
    subscriptions: Mutex<Vec<Value>>,
    /// interrupt 请求计数。
    interrupts: AtomicUsize,
    reject_send: Notify,
    /// HTTP → WS 的通知口（WS 升级后由 WS 任务取走）。
    notify: Mutex<Option<mpsc::UnboundedSender<HttpEvent>>>,
    /// 通知口的接收端（WS 升级时一次性取走；一个测试一个客户端连接）。
    events: Mutex<Option<mpsc::UnboundedReceiver<HttpEvent>>>,
}

impl FakeGateway {
    fn sends(&self) -> Vec<String> {
        self.sends.lock().unwrap().clone()
    }

    fn interrupts(&self) -> usize {
        self.interrupts.load(Ordering::SeqCst)
    }

    fn notify(&self, event: HttpEvent) {
        if let Some(tx) = self.notify.lock().unwrap().as_ref() {
            let _ = tx.send(event);
        }
    }

    fn record_send(&self, content: String) -> usize {
        let mut sends = self.sends.lock().unwrap();
        sends.push(content);
        sends.len()
    }
}

// ============================================================
// 假网关：HTTP/1.1 + WS 升级
// ============================================================
async fn handle_conn(mut stream: TcpStream, gateway: Arc<FakeGateway>) {
    let mut buf: Vec<u8> = Vec::new();
    loop {
        let Some((head, body)) = read_request(&mut stream, &mut buf).await else {
            return;
        };
        let path = request_path(&head);
        if path == "/ws" && is_websocket_upgrade(&head) {
            let Ok(ws) = upgrade_websocket(stream, &head).await else {
                return;
            };
            // 本次连接独占通知口（一个测试一个客户端连接）。
            let events = gateway.events.lock().unwrap().take();
            match events {
                Some(events) => drive_ws(ws, Arc::clone(&gateway), events).await,
                None => return,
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
            "/api/session/subscribe" => {
                let subscription = serde_json::from_slice(&body).unwrap_or_default();
                gateway.subscriptions.lock().unwrap().push(subscription);
                r#"{"ok":true}"#.to_string()
            }
            "/api/session/send" => {
                let content = serde_json::from_slice::<Value>(&body)
                    .ok()
                    .and_then(|v| v["content"].as_str().map(str::to_string))
                    .unwrap_or_default();
                let seq = gateway.record_send(content);
                if matches!(gateway.scenario, Scenario::RejectSecondSend) && seq == 2 {
                    gateway.reject_send.notified().await;
                    let _ = stream
                        .write_all(b"HTTP/1.1 500 Internal Server Error\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}")
                        .await;
                    return;
                }
                gateway.notify(HttpEvent::Send { seq });
                r#"{"ok":true,"request_id":"fake-req"}"#.to_string()
            }
            "/api/session/interrupt" => {
                gateway.interrupts.fetch_add(1, Ordering::SeqCst);
                gateway.notify(HttpEvent::Interrupt);
                r#"{"ok":true}"#.to_string()
            }
            // 预检读的配置状态（网关恒提供它）。
            "/api/settings/status" => {
                r#"{"valid":true,"setup_mode":false,"problems":[],"fingerprint":"fp-1"}"#
                    .to_string()
            }
            _ => r#"{"ok":true}"#.to_string(),
        };
        if send_json(&mut stream, &payload).await.is_err() {
            return;
        }
    }
}

/// 完成客户端握手，然后按场景推事件。
async fn drive_ws(
    mut ws: WebSocketStream<TcpStream>,
    gateway: Arc<FakeGateway>,
    mut events: mpsc::UnboundedReceiver<HttpEvent>,
) {
    if send_connected(&mut ws, "fake").await.is_err() {
        return;
    }

    let mut started = false;
    loop {
        tokio::select! {
            Some(event) = events.recv() => {
                let subscription = gateway.subscriptions.lock().unwrap().last().cloned();
                let mut output = ScriptedEvents { ws: &mut ws, subscription: subscription.as_ref() };
                match (gateway.scenario, event) {
                    (Scenario::Turns | Scenario::RejectSecondSend, HttpEvent::Send { seq }) => {
                        emit_turn(&mut output, seq).await;
                    }
                    (Scenario::HoldFirstTurn, HttpEvent::Send { seq: 1 }) => {
                        emit(&mut output, turn_started_event()).await;
                        emit(&mut output, assistant_event("slow")).await;
                    }
                    (Scenario::HoldFirstTurn, HttpEvent::FinishFirstTurn) => {
                        emit_result(&mut output, "turn-1", false).await;
                    }
                    (Scenario::Interrupt, HttpEvent::Send { .. }) => {
                        if !started {
                            started = true;
                            emit(&mut output, turn_started_event()).await;
                            emit(&mut output, assistant_event("cut")).await;
                        }
                    }
                    (Scenario::Interrupt, HttpEvent::Interrupt) => {
                        emit(&mut output, interrupted_event()).await;
                    }
                    (Scenario::InTurnForward, HttpEvent::Send { seq }) => {
                        if seq == 1 {
                            emit(&mut output, turn_started_event()).await;
                            emit(&mut output, assistant_event("long")).await;
                        } else {
                            // 第二条消息到达 = 第一轮可以收口了。
                            emit_result(&mut output, "turn-1", false).await;
                        }
                    }
                    (Scenario::ErrorThenSuccess, HttpEvent::Send { seq }) => {
                        emit(&mut output, turn_started_event()).await;
                        if seq == 1 {
                            emit_result(&mut output, "", true).await;
                        } else {
                            emit_result(&mut output, &format!("turn-{seq}"), false).await;
                        }
                    }
                    (Scenario::ErrorTurn, HttpEvent::Send { .. }) => {
                        emit(&mut output, turn_started_event()).await;
                        emit_result(&mut output, "", true).await;
                    }
                    (Scenario::StreamingTurn, HttpEvent::Send { .. }) => {
                        emit_streaming_turn(&mut output).await;
                    }
                    // 其余组合（如 Turns 场景收到 Interrupt）：不推事件。
                    _ => {}
                }
            }
            msg = ws.next() => match msg {
                // 客户端在 stdio 模式不走 WS 上行（消息走 HTTP）；连接结束即收摊。
                None | Some(Err(_)) => return,
                Some(Ok(_)) => {}
            },
        }
    }
}

async fn emit(output: &mut ScriptedEvents<'_>, event: Value) {
    let _ = output.send(event).await;
}

/// 一轮的完整事件序列（turn_started → assistant → result → done）。
async fn emit_turn(output: &mut ScriptedEvents<'_>, seq: usize) {
    emit(output, turn_started_event()).await;
    emit(output, assistant_event(&format!("turn-{seq}"))).await;
    emit_result(output, &format!("turn-{seq}"), false).await;
}

/// 轮末两帧（`turn_result` → `done`）：后端每条收口路径的真实帧序。`done` 是轮末
/// 信号（前端不得据此多产帧、也不得把它当成新的一轮）。
async fn emit_result(output: &mut ScriptedEvents<'_>, text: &str, is_error: bool) {
    emit(output, result_event(text, is_error)).await;
    emit(output, done_event()).await;
}

/// 流式轮次：reasoning → text → tool_use 增量 → 快照 → 工具结果 → result。
///
/// 覆盖三种块（thinking / text / tool_use）与全部收口点（类型切换、
/// `is_final`、消息收口），是 `--include-partial-messages` e2e 的素材。
async fn emit_streaming_turn(output: &mut ScriptedEvents<'_>) {
    emit(output, turn_started_event()).await;
    emit(output, reasoning_delta_event("pon")).await;
    emit(output, reasoning_delta_event("der")).await;
    emit(output, text_delta_event("Hel")).await;
    emit(output, text_delta_event("lo")).await;
    emit(output, tool_delta_event("call_1", "Bash", "{\"cmd", false)).await;
    emit(
        output,
        tool_delta_event("call_1", "Bash", "\": \"ls\"}", false),
    )
    .await;
    emit(output, tool_delta_event("call_1", "Bash", "", true)).await;
    emit(output, assistant_with_tool_event()).await;
    emit(output, tool_result_turn_event()).await;
    emit_result(output, "turn-1", false).await;
}

// ============================================================
// 假事件构造（形状与真实网关一致）
// ============================================================

fn turn_started_event() -> Value {
    json!({
        "type": "turn_started",
        "session_id": SESSION_ID,
        "created_at": "2026-01-01T00:00:00+00:00",
        "request_id": "fake",
    })
}

fn assistant_event(text: &str) -> Value {
    json!({
        "type": "assistant_turn",
        "uuid": "a-1",
        "content_blocks": [{"type": "text", "text": text}],
        "model": "fake-model",
        "stop_reason": "end_turn",
        "session_id": SESSION_ID,
        "created_at": "2026-01-01T00:00:00+00:00",
        "request_id": "fake",
    })
}

fn result_event(text: &str, is_error: bool) -> Value {
    let mut event = json!({
        "type": "turn_result",
        "uuid": "r-1",
        "subtype": if is_error { "error_during_execution" } else { "success" },
        "is_error": is_error,
        "num_turns": 1,
        "duration_ms": 5,
        "session_id": SESSION_ID,
        "created_at": "2026-01-01T00:00:00+00:00",
        "request_id": "fake",
    });
    if is_error {
        event["errors"] = json!(["boom"]);
    } else {
        event["result"] = json!(text);
    }
    event
}

fn done_event() -> Value {
    json!({
        "type": "done",
        "session_id": SESSION_ID,
        "created_at": "2026-01-01T00:00:00+00:00",
        "request_id": "fake",
    })
}

fn interrupted_event() -> Value {
    json!({
        "type": "interrupted",
        "dropped_request_ids": [],
        "session_id": SESSION_ID,
        "created_at": "2026-01-01T00:00:00+00:00",
        "request_id": "fake",
    })
}

// ---- 流式增量（`--include-partial-messages`） ----

fn reasoning_delta_event(text: &str) -> Value {
    json!({
        "type": "reasoning",
        "content": text,
        "session_id": SESSION_ID,
        "created_at": "2026-01-01T00:00:00+00:00",
        "request_id": "fake",
    })
}

fn text_delta_event(text: &str) -> Value {
    json!({
        "type": "text",
        "content": text,
        "session_id": SESSION_ID,
        "created_at": "2026-01-01T00:00:00+00:00",
        "request_id": "fake",
    })
}

fn tool_delta_event(id: &str, name: &str, fragment: &str, is_final: bool) -> Value {
    json!({
        "type": "tool_call_stream",
        "tool_call_id": id,
        "tool_name": name,
        "args_fragment": fragment,
        "is_final": is_final,
        "session_id": SESSION_ID,
        "created_at": "2026-01-01T00:00:00+00:00",
        "request_id": "fake",
    })
}

/// 与 `emit_streaming_turn` 的增量对应的快照（thinking + text + tool_use）。
fn assistant_with_tool_event() -> Value {
    json!({
        "type": "assistant_turn",
        "uuid": "a-1",
        "content_blocks": [
            {"type": "thinking", "thinking": "ponder"},
            {"type": "text", "text": "Hello"},
            {"type": "tool_use", "id": "call_1", "name": "Bash", "input": {"cmd": "ls"}},
        ],
        "model": "fake-model",
        "stop_reason": "tool_use",
        "usage": {"input_tokens": 10, "output_tokens": 4, "cached_tokens": 0},
        "session_id": SESSION_ID,
        "created_at": "2026-01-01T00:00:00+00:00",
        "request_id": "fake",
    })
}

fn tool_result_turn_event() -> Value {
    json!({
        "type": "tool_result_turn",
        "uuid": "t-1",
        "tool_use_id": "call_1",
        "tool_name": "Bash",
        "content": "file1\nfile2",
        "is_error": false,
        "session_id": SESSION_ID,
        "created_at": "2026-01-01T00:00:00+00:00",
        "request_id": "fake",
    })
}
// ============================================================
// 测试 harness
// ============================================================
/// 被测进程（真实 `wing` 二进制，常驻 stdio 形态）。
struct WingProcess {
    child: tokio::process::Child,
    stdin: Option<tokio::process::ChildStdin>,
    stdout: BufReader<tokio::process::ChildStdout>,
    stderr: BufReader<tokio::process::ChildStderr>,
    /// 已读到的 stdout 帧（累积，供多条件断言复用）。
    frames: Vec<Value>,
}

impl WingProcess {
    /// 常驻 stdio（stream-json in + out）形态。
    async fn spawn(home: &Path) -> Self {
        Self::spawn_with(home, &[]).await
    }

    /// 额外 CLI 参数（如 `-p`）叠加在常驻形态之上。
    async fn spawn_with(home: &Path, extra: &[&str]) -> Self {
        let mut args = vec![
            "--input-format",
            "stream-json",
            "--output-format",
            "stream-json",
        ];
        args.extend_from_slice(extra);
        let mut child = wing_command(&args, home)
            .env("HOME", home)
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();
        let stdin = child.stdin.take().unwrap();
        let stdout = BufReader::new(child.stdout.take().unwrap());
        let stderr = BufReader::new(child.stderr.take().unwrap());
        Self {
            child,
            stdin: Some(stdin),
            stdout,
            stderr,
            frames: Vec::new(),
        }
    }

    /// 投一条 stdin NDJSON 帧。
    async fn write_line(&mut self, line: &str) {
        self.write_bytes(format!("{line}\n").as_bytes()).await;
    }

    async fn write_bytes(&mut self, bytes: &[u8]) {
        let stdin = self.stdin.as_mut().expect("stdin still open");
        stdin.write_all(bytes).await.unwrap();
        stdin.flush().await.unwrap();
    }

    /// 关掉 stdin（EOF 收尾信号）。
    fn close_stdin(&mut self) {
        self.stdin = None;
    }

    /// 读 stdout 直到出现满足 `pred` 的**新**帧；返回该帧。
    async fn read_frame(&mut self, what: &str, pred: impl Fn(&Value) -> bool) -> Value {
        if let Some(found) = self.frames.iter().find(|f| pred(f)) {
            return found.clone();
        }
        let deadline = tokio::time::Instant::now() + READ_TIMEOUT;
        loop {
            let mut line = String::new();
            let read = tokio::time::timeout_at(deadline, self.stdout.read_line(&mut line))
                .await
                .unwrap_or_else(|_| {
                    panic!(
                        "timed out waiting for {what}; frames so far: {:?}",
                        self.frames
                    )
                })
                .unwrap();
            if read == 0 {
                // stdout 提前关闭 = 进程退出了：把 stderr 一起带进诊断。
                let stderr = self.drain_stderr().await;
                panic!(
                    "stdout closed while waiting for {what}; frames: {:?}\nstderr: {stderr}",
                    self.frames
                );
            }
            let value: Value = serde_json::from_str(line.trim_end())
                .unwrap_or_else(|e| panic!("non-JSON stdout line ({e}): {line}"));
            self.frames.push(value.clone());
            if pred(&value) {
                return value;
            }
        }
    }

    /// 进程是否仍存活（终态帧之后不得提前退出）。
    fn is_running(&mut self) -> bool {
        self.child.try_wait().unwrap().is_none()
    }

    /// 读干 stderr（进程退出后立即 EOF；有界等待，避免诊断本身挂住）。
    async fn drain_stderr(&mut self) -> String {
        let mut stderr = String::new();
        let _ = tokio::time::timeout(
            Duration::from_secs(5),
            self.stderr.read_to_string(&mut stderr),
        )
        .await;
        stderr
    }

    async fn wait_for_stdin_read_error(&mut self) -> String {
        let deadline = tokio::time::Instant::now() + READ_TIMEOUT;
        let mut stderr = String::new();
        loop {
            let start = stderr.len();
            let read = tokio::time::timeout_at(deadline, self.stderr.read_line(&mut stderr))
                .await
                .unwrap_or_else(|_| panic!("timed out waiting for stdin read error: {stderr}"))
                .unwrap();
            assert_ne!(
                read, 0,
                "stderr closed before the stdin read error: {stderr}"
            );
            if stderr[start..].contains(STDIN_READ_ERROR) {
                return stderr;
            }
        }
    }

    /// 等进程退出，收齐 stdout 帧并保留 stderr 供诊断断言。
    async fn expect_exit(&mut self, code: i32) -> String {
        self.close_stdin();
        let mut stdout = String::new();
        let mut stderr = String::new();
        let (status, _, _) = tokio::time::timeout(EXIT_TIMEOUT, async {
            tokio::try_join!(
                self.child.wait(),
                self.stdout.read_to_string(&mut stdout),
                self.stderr.read_to_string(&mut stderr),
            )
        })
        .await
        .unwrap_or_else(|_| panic!("process did not exit; frames so far: {:?}", self.frames))
        .unwrap();
        self.frames.extend(stdout.lines().map(|line| {
            serde_json::from_str(line)
                .unwrap_or_else(|e| panic!("non-JSON stdout line ({e}): {line}"))
        }));
        assert_eq!(
            status.code(),
            Some(code),
            "unexpected exit code\nstderr: {stderr}\nframes: {:?}",
            self.frames
        );
        stderr
    }

    fn assert_successful_results(&self, expected: &[&str]) {
        let results: Vec<_> = self.frames.iter().filter(|f| is_result(f)).collect();
        assert_eq!(results.len(), expected.len(), "{:?}", self.frames);
        for (result, text) in results.into_iter().zip(expected) {
            assert_eq!(result["subtype"], "success");
            assert_eq!(result["is_error"], false);
            assert_eq!(result["result"], *text);
        }
    }
}

// ============================================================
// stdin 帧构造
// ============================================================

fn initialize_frame() -> String {
    json!({
        "type": "control_request",
        "request_id": "init-1",
        "request": {"subtype": "initialize", "hooks": null, "agents": null},
    })
    .to_string()
}

fn user_frame(content: &str) -> String {
    json!({
        "type": "user",
        "message": {"role": "user", "content": content},
    })
    .to_string()
}

fn interrupt_frame() -> String {
    json!({
        "type": "control_request",
        "request_id": "int-1",
        "request": {"subtype": "interrupt"},
    })
    .to_string()
}

fn is_result(frame: &Value) -> bool {
    frame["type"] == "result"
}

/// stdout 里的 `stream_event` 帧（按顺序）。
fn stream_frames(frames: &[Value]) -> Vec<&Value> {
    frames
        .iter()
        .filter(|f| f["type"] == "stream_event")
        .collect()
}

/// `stream_event` 帧的 event 类型序列。
fn stream_event_types(frames: &[Value]) -> Vec<&str> {
    stream_frames(frames)
        .iter()
        .map(|f| f["event"]["type"].as_str().unwrap_or("<missing>"))
        .collect()
}

fn cleanup(home: &PathBuf) {
    let _ = std::fs::remove_dir_all(home);
}

// ============================================================
// 测试
// ============================================================

/// Bind a port, publish it in a scratch `WING_HOME`, serve `scenario` there.
async fn start_gateway(scenario: Scenario, tag: &str) -> (PathBuf, Arc<FakeGateway>, u16) {
    let (notify_tx, notify_rx) = mpsc::unbounded_channel();
    let gateway = Arc::new(FakeGateway {
        scenario,
        sends: Mutex::new(Vec::new()),
        subscriptions: Mutex::default(),
        interrupts: AtomicUsize::new(0),
        reject_send: Notify::new(),
        notify: Mutex::new(Some(notify_tx)),
        events: Mutex::new(Some(notify_rx)),
    });
    let (home, port) = start_fake_gateway("wing-e2e", tag, Arc::clone(&gateway), handle_conn).await;
    (home, gateway, port)
}

/// 多轮：两条 result 依次到达、之间进程不退出；EOF 后退出码 = 0。
#[tokio::test]
async fn resident_serves_multiple_turns_and_exits_on_eof() {
    let (home, gateway, _port) = start_gateway(Scenario::Turns, "resident-turns").await;
    let mut wing = WingProcess::spawn(&home).await;

    wing.write_line(&initialize_frame()).await;
    wing.write_line(&user_frame("first")).await;

    // 第一轮结束 ≠ 进程结束。
    let r1 = wing.read_frame("result #1", is_result).await;
    assert_eq!(r1["subtype"], "success");
    assert_eq!(r1["result"], "turn-1");
    assert!(wing.is_running(), "常驻进程不得在第一条 result 后退出");

    // 第二轮：轮间消息同样转发并产出自己的 result。
    wing.write_line(&user_frame("second")).await;
    let r2 = wing
        .read_frame("result #2", |f| is_result(f) && f["result"] == "turn-2")
        .await;
    assert_eq!(r2["subtype"], "success");

    // 顺序：result#1 先于 result#2；总数恰好两条（不多不少）。
    let results: Vec<&Value> = wing.frames.iter().filter(|f| is_result(f)).collect();
    assert_eq!(results.len(), 2, "两轮各一条 result：{:?}", wing.frames);
    assert_eq!(results[0]["result"], "turn-1");
    assert_eq!(results[1]["result"], "turn-2");

    // 假网关侧看到两条消息（首轮 prompt + 第二轮转发）。
    assert_eq!(
        gateway.sends(),
        vec!["first".to_string(), "second".to_string()]
    );

    // EOF 收尾：退出码 = 最后一轮（成功 = 0）。
    wing.close_stdin();
    let stderr = wing.expect_exit(0).await;
    assert!(!stderr.contains(STDIN_READ_ERROR), "{stderr}");
    wing.assert_successful_results(&["turn-1", "turn-2"]);
    cleanup(&home);
    assert_live_subscription(
        &gateway.subscriptions.lock().unwrap(),
        SESSION_ID,
        STREAM_KINDS,
    );
}

/// b) EOF 落在轮中：等该轮终态后才退出，迟到的 result 仍然产出。
#[tokio::test]
async fn resident_eof_waits_for_the_in_flight_turn() {
    let (home, gateway, _port) = start_gateway(Scenario::HoldFirstTurn, "resident-eof").await;
    let mut wing = WingProcess::spawn(&home).await;

    wing.write_line(&user_frame("slow")).await;
    // 轮已开始（assistant 已到），终态还没来。
    wing.read_frame("assistant frame", |f| f["type"] == "assistant")
        .await;

    // 关 stdin：在途轮必须等到它的终态，迟到的 result 仍要写出去。
    wing.close_stdin();
    // Give the child a bounded chance to observe EOF while the result is still withheld.
    let early_exit = tokio::time::timeout(Duration::from_millis(200), wing.child.wait()).await;
    assert!(
        early_exit.is_err(),
        "resident exited before the in-flight result: {early_exit:?}"
    );
    gateway.notify(HttpEvent::FinishFirstTurn);
    let result = wing
        .read_frame("result of the in-flight turn", is_result)
        .await;
    assert_eq!(result["result"], "turn-1");
    assert_eq!(result["subtype"], "success");

    let stderr = wing.expect_exit(0).await;
    assert!(!stderr.contains(STDIN_READ_ERROR), "{stderr}");
    assert_eq!(gateway.sends(), ["slow"]);
    wing.assert_successful_results(&["turn-1"]);
    cleanup(&home);
}

#[tokio::test]
async fn resident_read_error_after_success_fails_the_process() {
    let (home, gateway, _port) = start_gateway(Scenario::Turns, "resident-stdin-error").await;
    let mut wing = WingProcess::spawn(&home).await;

    wing.write_line(&user_frame("first")).await;
    wing.read_frame("first result", is_result).await;

    let mut input = b"\xff\n".to_vec();
    input.extend(format!("{}\n", user_frame("second")).bytes());
    wing.write_bytes(&input).await;

    let stderr = wing.expect_exit(1).await;
    assert_stdin_read_error(&stderr);
    assert_eq!(gateway.sends(), ["first"]);
    wing.assert_successful_results(&["turn-1"]);
    cleanup(&home);
}

#[tokio::test]
async fn resident_read_error_waits_for_the_in_flight_turn() {
    let (home, gateway, _port) =
        start_gateway(Scenario::HoldFirstTurn, "resident-stdin-in-flight").await;
    let mut wing = WingProcess::spawn(&home).await;

    wing.write_line(&user_frame("first")).await;
    wing.read_frame("assistant frame", |f| f["type"] == "assistant")
        .await;
    wing.write_bytes(b"\xff\n").await;
    let mut stderr = wing.wait_for_stdin_read_error().await;
    assert!(
        wing.is_running(),
        "resident exited before the in-flight result"
    );

    gateway.notify(HttpEvent::FinishFirstTurn);
    stderr.push_str(&wing.expect_exit(1).await);
    assert_stdin_read_error(&stderr);
    assert_eq!(gateway.sends(), ["first"]);
    wing.assert_successful_results(&["turn-1"]);
    cleanup(&home);
}

#[tokio::test]
async fn resident_reports_read_error_when_forwarding_also_fails() {
    let (home, gateway, _port) =
        start_gateway(Scenario::RejectSecondSend, "resident-send-error").await;
    let mut wing = WingProcess::spawn(&home).await;
    wing.write_line(&user_frame("first")).await;
    wing.read_frame("first result", is_result).await;

    let mut input = format!("{}\n", user_frame("second")).into_bytes();
    input.extend_from_slice(b"\xff\n");
    wing.write_bytes(&input).await;

    // Release the failed HTTP response only after the reader has recorded the stdin error.
    let logs = home.join("tui/logs");
    tokio::time::timeout(READ_TIMEOUT, async {
        loop {
            if std::fs::read_dir(&logs).unwrap().flatten().any(|file| {
                std::fs::read_to_string(file.path())
                    .unwrap_or_default()
                    .contains("reading stdin failed")
            }) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("reader should record the stdin error while the HTTP response is withheld");
    gateway.reject_send.notify_one();

    let stderr = wing.expect_exit(1).await;
    assert_stdin_read_error(&stderr);
    assert!(stderr.contains("Failed to send message"), "{stderr}");
    assert!(stderr.contains("500"), "{stderr}");
    assert_eq!(gateway.sends(), ["first", "second"]);
    wing.assert_successful_results(&["turn-1"]);
    cleanup(&home);
}

#[tokio::test]
async fn resident_distinguishes_read_error_from_eof_before_first_prompt() {
    let (home, gateway, _port) = start_gateway(Scenario::Turns, "resident-stdin-no-prompt").await;
    let mut wing = WingProcess::spawn(&home).await;
    wing.write_bytes(b"\xff\n").await;
    let stderr = wing.expect_exit(1).await;
    assert_stdin_read_error(&stderr);
    assert!(
        !stderr.contains("stdin closed before receiving user message"),
        "{stderr}"
    );
    assert!(gateway.sends().is_empty());
    wing.assert_successful_results(&[]);
    cleanup(&home);

    let (home, gateway, _port) = start_gateway(Scenario::Turns, "resident-stdin-empty-eof").await;
    let mut wing = WingProcess::spawn(&home).await;
    let stderr = wing.expect_exit(1).await;
    assert!(
        stderr.contains("stdin closed before receiving user message"),
        "{stderr}"
    );
    assert!(!stderr.contains(STDIN_READ_ERROR), "{stderr}");
    assert!(gateway.sends().is_empty());
    wing.assert_successful_results(&[]);
    cleanup(&home);
}

#[tokio::test]
async fn resident_skips_invalid_json_without_failing_eof() {
    let (home, gateway, _port) = start_gateway(Scenario::Turns, "resident-invalid-json").await;
    let mut wing = WingProcess::spawn(&home).await;
    wing.write_line(&user_frame("first")).await;
    wing.read_frame("first result", is_result).await;
    wing.write_line("{").await;
    wing.write_line(&user_frame("second")).await;

    let stderr = wing.expect_exit(0).await;
    assert!(!stderr.contains(STDIN_READ_ERROR), "{stderr}");
    assert_eq!(gateway.sends(), ["first", "second"]);
    wing.assert_successful_results(&["turn-1", "turn-2"]);
    cleanup(&home);
}

fn assert_stdin_read_error(stderr: &str) {
    assert_eq!(stderr.matches(STDIN_READ_ERROR).count(), 1, "{stderr}");
    assert!(stderr.contains("InvalidData"), "{stderr}");
}

/// c) 中断形状（CloudCLI）：interrupt → interrupted → 合成终态帧 +
/// control_response；stdin 释放后退出（退出码 0）。
#[tokio::test]
async fn resident_interrupt_synthesizes_terminal_frame_and_exits_on_release() {
    let (home, gateway, _port) = start_gateway(Scenario::Interrupt, "resident-interrupt").await;
    let mut wing = WingProcess::spawn(&home).await;

    wing.write_line(&initialize_frame()).await;
    wing.write_line(&user_frame("cut me short")).await;
    wing.read_frame("assistant frame", |f| f["type"] == "assistant")
        .await;

    // 编排器的「停止」按钮：control_request{interrupt}（SDK 在 await 应答）。
    wing.write_line(&interrupt_frame()).await;

    // 应答纪律：control_response 必须回 success + 原 request_id（initialize
    // 的应答也在流里，按 request_id 区分）。
    let response = wing
        .read_frame("control_response for int-1", |f| {
            f["type"] == "control_response" && f["response"]["request_id"] == "int-1"
        })
        .await;
    assert_eq!(response["response"]["subtype"], "success");
    assert_eq!(response["response"]["request_id"], "int-1");

    // 终态帧纪律：interrupted 不发 turn_result，前端补一条合成 result。
    let terminal = wing
        .read_frame("synthesized terminal frame", is_result)
        .await;
    assert_eq!(terminal["subtype"], "error_during_execution");
    assert_eq!(terminal["is_error"], true);
    assert_eq!(terminal["terminal_reason"], "aborted_streaming");
    assert!(terminal.get("result").is_none(), "{terminal}");
    assert_eq!(gateway.interrupts(), 1, "中断必须打到网关");

    // release：关 stdin → 退出（中止是编排器主动动作 → 退出码 0）。
    wing.close_stdin();
    wing.expect_exit(0).await;
    cleanup(&home);
}

/// d) 轮中消息：turn 未结束时再投 `user` → 转发 `POST /api/session/send`。
#[tokio::test]
async fn resident_forwards_in_turn_user_messages() {
    let (home, gateway, _port) = start_gateway(Scenario::InTurnForward, "resident-in-turn").await;
    let mut wing = WingProcess::spawn(&home).await;

    wing.write_line(&user_frame("first")).await;
    wing.read_frame("assistant frame", |f| f["type"] == "assistant")
        .await;

    // 轮还没结束：这条消息不得丢弃，必须转发（网关 inbox 决定 steer / 排队）。
    wing.write_line(&user_frame("while busy")).await;

    // 假网关收到第二条 send 才推第一轮的 result——它到了即证明转发成功。
    let result = wing.read_frame("result of turn 1", is_result).await;
    assert_eq!(result["result"], "turn-1");

    assert_eq!(
        gateway.sends(),
        vec!["first".to_string(), "while busy".to_string()],
        "轮中消息必须逐字转发到 POST /api/session/send"
    );

    wing.close_stdin();
    wing.expect_exit(0).await;
    cleanup(&home);
}

/// e) 退出码口径：最后一轮结果说了算（先失败后成功 = 0；最后一轮失败 ≠ 0）。
#[tokio::test]
async fn resident_exit_code_follows_the_last_turn() {
    // 先失败后成功 → 0。
    let (home, _gateway, _port) =
        start_gateway(Scenario::ErrorThenSuccess, "resident-exit-0").await;
    let mut wing = WingProcess::spawn(&home).await;

    wing.write_line(&user_frame("fails")).await;
    let failed = wing.read_frame("failed result", is_result).await;
    assert_eq!(failed["is_error"], true);

    wing.write_line(&user_frame("succeeds")).await;
    let ok = wing
        .read_frame("successful result", |f| {
            is_result(f) && f["is_error"] == false
        })
        .await;
    assert_eq!(ok["result"], "turn-2");

    wing.close_stdin();
    wing.expect_exit(0).await;
    cleanup(&home);

    // 最后一轮失败 → 非零。
    let (home, _gateway, _port) = start_gateway(Scenario::ErrorTurn, "resident-exit-1").await;
    let mut wing = WingProcess::spawn(&home).await;

    wing.write_line(&user_frame("fails")).await;
    let failed = wing.read_frame("failed result", is_result).await;
    assert_eq!(failed["is_error"], true);
    assert_eq!(failed["subtype"], "error_during_execution");

    wing.close_stdin();
    wing.expect_exit(1).await;
    cleanup(&home);
}

/// 空消息不得造成挂死：空文本在后端不驱动任何一轮（`run_turn` 直接 return、
/// 不发终态帧）——常驻模式跳过它的发送/转发，EOF 立即退出。
#[tokio::test]
async fn resident_skips_empty_messages_and_exits_on_eof() {
    let (home, gateway, _port) = start_gateway(Scenario::Turns, "resident-empty").await;
    let mut wing = WingProcess::spawn(&home).await;

    // 首条 = 空 prompt（如只有非文本 block 的消息）；第二条 = 轮间空消息。
    wing.write_line(&user_frame("")).await;
    wing.write_line(&user_frame("")).await;
    wing.close_stdin();

    wing.expect_exit(0).await;
    assert!(
        gateway.sends().is_empty(),
        "空消息不得转发（它们永远不会成轮）：{:?}",
        gateway.sends()
    );
    cleanup(&home);
}

/// `-p` + stream-json 组合：CLI prompt 是首轮，stdin 后续消息仍成新轮，
/// EOF 退出。
#[tokio::test]
async fn resident_with_cli_prompt_keeps_serving_stdin_turns() {
    let (home, gateway, _port) = start_gateway(Scenario::Turns, "resident-cli-prompt").await;
    let mut wing = WingProcess::spawn_with(&home, &["-p", "from cli"]).await;

    // 首轮 = CLI prompt（不等 stdin）。
    let r1 = wing.read_frame("result #1", is_result).await;
    assert_eq!(r1["result"], "turn-1");
    assert!(wing.is_running(), "常驻：CLI prompt 轮结束后进程仍在");

    // stdin 消息成新轮。
    wing.write_line(&user_frame("from stdin")).await;
    let r2 = wing
        .read_frame("result #2", |f| is_result(f) && f["result"] == "turn-2")
        .await;
    assert_eq!(r2["result"], "turn-2");

    assert_eq!(
        gateway.sends(),
        vec!["from cli".to_string(), "from stdin".to_string()]
    );

    wing.close_stdin();
    wing.expect_exit(0).await;
    cleanup(&home);
}

/// `--include-partial-messages`：一轮流式会话的帧序关键性质——
/// `message_start` 先于任何块、`message_start.id == 快照帧 message.id`、
/// 块 start/stop 配对、`message_stop` 先于快照帧、`input_json_delta` 增量
/// 拼接等于工具入参、快照之后不再有流式帧。
#[tokio::test]
async fn resident_streams_partial_messages_when_flagged() {
    let (home, gateway, _port) = start_gateway(Scenario::StreamingTurn, "streaming-on").await;
    let mut wing = WingProcess::spawn_with(&home, &["--include-partial-messages"]).await;

    wing.write_line(&user_frame("go")).await;
    let result = wing.read_frame("result", is_result).await;
    assert_eq!(result["result"], "turn-1");

    let frames = wing.frames.clone();
    assert_eq!(
        frames.last().unwrap()["type"],
        "result",
        "result 仍是最后一帧：{:?}",
        frames
    );
    assert_eq!(frames[0]["type"], "stream_event", "首个协议帧就是增量帧");
    assert_eq!(
        stream_event_types(&frames),
        vec![
            "message_start",
            "content_block_start",
            "content_block_delta",
            "content_block_delta",
            "content_block_stop",
            "content_block_start",
            "content_block_delta",
            "content_block_delta",
            "content_block_stop",
            "content_block_start",
            "content_block_delta",
            "content_block_delta",
            "content_block_stop",
            "message_delta",
            "message_stop",
        ],
        "{frames:?}"
    );

    let stream = stream_frames(&frames);
    // 信封字段（SDKPartialAssistantMessage）。
    for frame in &stream {
        assert_eq!(frame["parent_tool_use_id"], Value::Null);
        assert_eq!(frame["session_id"], SESSION_ID);
        assert!(frame["uuid"].as_str().unwrap().starts_with("wing_"));
    }

    // 块序列：thinking(0) → text(1) → tool_use(2)，index 单调。
    let block_types: Vec<&str> = stream
        .iter()
        .filter(|f| f["event"]["type"] == "content_block_start")
        .map(|f| f["event"]["content_block"]["type"].as_str().unwrap())
        .collect();
    assert_eq!(
        block_types,
        vec!["thinking", "text", "tool_use"],
        "{frames:?}"
    );
    let indexes: Vec<u64> = stream
        .iter()
        .filter(|f| f["event"]["type"] == "content_block_start")
        .map(|f| f["event"]["index"].as_u64().unwrap())
        .collect();
    assert_eq!(indexes, vec![0, 1, 2]);
    assert_eq!(
        stream
            .iter()
            .filter(|f| f["event"]["type"] == "content_block_start")
            .count(),
        stream
            .iter()
            .filter(|f| f["event"]["type"] == "content_block_stop")
            .count(),
        "每个块都要收口"
    );
    assert_eq!(
        stream
            .iter()
            .find(|f| f["event"]["content_block"]["type"] == "tool_use")
            .unwrap()["event"]["content_block"]["id"],
        "call_1"
    );

    // input_json_delta 增量透传：拼接 == 工具入参（provider 侧片段不重发）。
    let partial: String = stream
        .iter()
        .filter_map(|f| f["event"]["delta"]["partial_json"].as_str())
        .collect();
    assert_eq!(partial, "{\"cmd\": \"ls\"}");

    // message_delta 与快照帧同值（stop_reason / output_tokens）。
    let message_delta = stream
        .iter()
        .find(|f| f["event"]["type"] == "message_delta")
        .unwrap();
    assert_eq!(message_delta["event"]["delta"]["stop_reason"], "tool_use");
    assert_eq!(message_delta["event"]["usage"], json!({"output_tokens": 4}));

    // id 一致性（硬要求）：message_start.id == 快照帧 message.id；
    // message_stop 先于快照帧；快照之后没有该消息的流式帧。
    let start_id = stream[0]["event"]["message"]["id"].as_str().unwrap();
    assert_ne!(
        start_id, "msg_a-1",
        "id 是流式侧铸的（不是既有 msg_{{uuid}}）"
    );
    let stop_at = frames
        .iter()
        .position(|f| f["type"] == "stream_event" && f["event"]["type"] == "message_stop")
        .unwrap();
    let assistant_at = frames
        .iter()
        .position(|f| f["type"] == "assistant")
        .unwrap();
    assert!(
        stop_at < assistant_at,
        "message_stop 必须先于快照帧: {frames:?}"
    );
    assert_eq!(
        frames[assistant_at]["message"]["id"].as_str(),
        Some(start_id)
    );
    assert_eq!(
        frames[assistant_at]["uuid"], "a-1",
        "帧 uuid 仍是链事件 uuid"
    );
    assert!(
        frames[assistant_at + 1..]
            .iter()
            .all(|f| f["type"] != "stream_event"),
        "快照之后不得再有流式帧: {frames:?}"
    );

    // 工具结果帧与终态帧照旧。
    assert!(
        frames
            .iter()
            .any(|f| f["type"] == "user" && f["tool_use_result"]["tool_use_id"] == "call_1")
    );

    wing.close_stdin();
    wing.expect_exit(0).await;
    cleanup(&home);
    let mut kinds = STREAM_KINDS.to_vec();
    kinds.extend(["text", "reasoning", "tool_call_stream"]);
    assert_live_subscription(&gateway.subscriptions.lock().unwrap(), SESSION_ID, &kinds);
}

/// 不带 flag：同一条流式轮次零 `stream_event` 帧，快照 id 保持既有形状
/// （`msg_{事件 uuid}`）——「零行为变化」的 e2e 兜底。
#[tokio::test]
async fn resident_emits_no_stream_frames_without_the_flag() {
    let (home, _gateway, _port) = start_gateway(Scenario::StreamingTurn, "streaming-off").await;
    let mut wing = WingProcess::spawn(&home).await;

    wing.write_line(&user_frame("go")).await;
    let result = wing.read_frame("result", is_result).await;
    assert_eq!(result["result"], "turn-1");

    let frames = wing.frames.clone();
    assert!(
        frames.iter().all(|f| f["type"] != "stream_event"),
        "无 flag：不得有 stream_event 帧: {frames:?}"
    );
    let assistant = frames.iter().find(|f| f["type"] == "assistant").unwrap();
    assert_eq!(assistant["message"]["id"], "msg_a-1");
    assert_eq!(assistant["message"]["stop_reason"], "tool_use");
    assert_eq!(assistant["message"]["content"][1]["text"], "Hello");
    assert!(
        frames
            .iter()
            .any(|f| { f["type"] == "user" && f["tool_use_result"]["tool_use_id"] == "call_1" })
    );

    wing.close_stdin();
    wing.expect_exit(0).await;
    cleanup(&home);
}
