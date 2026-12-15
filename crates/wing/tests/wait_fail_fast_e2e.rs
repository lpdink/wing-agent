//! End-to-end: `wing wait` against a fake gateway.
//!
//! Regression test for the fail-fast contract (2026-09-13 incident):
//!
//! - `wing wait` used to `warn!` and keep looping when `recv_event()` returned
//!   `None`. A closed tokio channel returns `None` instantly, so the process
//!   burned 100% CPU until `--timeout` and never told anyone *why*.
//! - The CLI also never initialized logging outside TUI / stdio, so the read
//!   task's real error (`Space limit exceeded: Message too long: … > 16777216`)
//!   went nowhere.
//!
//! These tests drive the real binary against a minimal in-process HTTP + WS
//! server: one stream dies with an oversized frame (exactly what a >16 MiB
//! `sync_session` payload does), the other delivers a normal `TurnResult`.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use futures_util::SinkExt;
use tokio::io::AsyncWriteExt;
use tokio::net::TcpStream;
use tokio::sync::Notify;
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::Message;

mod common;

use common::e2e::{
    RUN_TIMEOUT, header_value, is_websocket_upgrade, read_request, request_path, request_target,
    run_wing, send_connected, start_fake_gateway, upgrade_websocket, wait_for_ws_disconnect,
    wing_command,
};

/// The client's per-frame receive limit (tungstenite default).
const FRAME_LIMIT: usize = 16 * 1024 * 1024;

// A fake session that is "working" until the outcome is delivered over WS.
const SESSION_ID: &str = "20260101-000000-testtest";

/// The naive local ISO the gateway stamps on a closed turn (`last_turn_end`).
const IDLE_TURN_END: &str = "2026-01-01T00:00:03.000001";

/// What the fake gateway does once the client is subscribed.
#[derive(Clone, Copy)]
enum Scenario {
    /// Kill the client's read task with a frame one byte over the limit.
    OversizedFrame,
    /// Deliver a normal turn completion.
    TurnResult,
    /// The session is already `idle` and its last closed turn failed:
    /// `/api/session/info` carries `last_turn_subtype: error_during_execution`.
    AlreadyIdleError,
    /// Same, but the last closed turn succeeded (`last_turn_subtype: success`).
    AlreadyIdleSuccess,
    /// `working` at the initial check, `idle` + an error verdict afterwards — the
    /// 1 Hz poll exit is the only path that can finish this wait (no WS frame).
    PollToIdleError,
    /// Stays `working` forever with no WS frame: the wait must time out.
    NeverFinishes,
    /// `/api/session/info` answers 404: the wait's unknown-session error exit.
    InfoFails,
}

impl Scenario {
    /// Only these two scenarios deliver a WS frame; the rest are decided on the
    /// HTTP side (`wing wait` may close the socket without ever reading a frame).
    fn sends_ws_frame(self) -> bool {
        matches!(self, Scenario::OversizedFrame | Scenario::TurnResult)
    }
}

struct WaitGateway {
    scenario: Scenario,
    subscription_answered: AtomicBool,
    info_sent: Notify,
    /// How many `/api/session/info` calls were answered (the `PollToIdle*`
    /// scenarios flip from `working` to `idle` after the first one).
    info_calls: AtomicUsize,
}

/// The tail `/api/session/info` carries for a closed turn.
fn closed_turn(subtype: &str) -> String {
    format!(r#","last_turn_end":"{IDLE_TURN_END}","last_turn_subtype":"{subtype}""#)
}

/// `/api/session/info` stub: `working` while a WS outcome is still pending, or
/// `idle` with the last closed turn's `last_turn_subtype` / `last_turn_end`.
fn session_info_payload(scenario: Scenario, first_call: bool) -> String {
    let (status, last_turn) = match scenario {
        Scenario::AlreadyIdleError => ("idle", closed_turn("error_during_execution")),
        Scenario::AlreadyIdleSuccess => ("idle", closed_turn("success")),
        // First check sees the session working; the poll sees it closed.
        Scenario::PollToIdleError if !first_call => ("idle", closed_turn("error_during_execution")),
        _ => ("working", String::new()),
    };
    format!(
        r#"{{"model":"test","api_url":"http://x","tools":[],"total_tokens":0,"context_window_tokens":1,"thinking":false,"reasoning_effort":null,"yolo":false,"session_name":null,"status":"{status}","context_stats":{{"message_count":0,"total_tokens":0}}{last_turn}}}"#
    )
}

/// `/api/session/get` stub: the idle exits call it to pick a best-effort
/// `result` (the last assistant message with text).
fn session_get_payload() -> String {
    format!(
        r#"{{"session_id":"{SESSION_ID}","name":null,"template_name":null,"workspace":null,"status":"idle","messages":[{{"role":"user","content":"go"}},{{"role":"assistant","content":"the last closed turn"}}],"agent":null}}"#
    )
}

/// `common::e2e::send_json` 固定回 200；这里要带状态行（`InfoFails` 的 404）。
async fn send_response(stream: &mut TcpStream, status: &str, payload: &str) -> std::io::Result<()> {
    let response = format!(
        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\n\
         Content-Length: {}\r\nConnection: keep-alive\r\n\r\n{payload}",
        payload.len(),
    );
    stream.write_all(response.as_bytes()).await
}

async fn handle_conn(mut stream: TcpStream, gateway: Arc<WaitGateway>) {
    let mut buf = Vec::new();
    while let Some((head, body)) = read_request(&mut stream, &mut buf).await {
        let path = request_path(&head);
        if path == "/ws" && is_websocket_upgrade(&head) {
            if let Ok(ws) = upgrade_websocket(stream, &head).await {
                drive_ws(ws, gateway).await;
            }
            return;
        }

        // 状态行 + body：`Scenario::InfoFails` 要一次真实的 404（不在内存的会话）。
        let (status, payload): (&str, String) = match path {
            "/api/health" => (
                "200 OK",
                r#"{"service":"wing-gateway","status":"ok","version":"test","uptime":1}"#
                    .to_string(),
            ),
            "/api/session/subscribe" => {
                let request: serde_json::Value = serde_json::from_slice(&body).unwrap();
                assert_eq!(request["session_id"], SESSION_ID);
                assert_eq!(header_value(&head, "x-client-id"), Some("fake"));
                ("200 OK", "{}".to_string())
            }
            "/api/session/info" => {
                assert!(
                    gateway.subscription_answered.load(Ordering::Relaxed),
                    "session info arrived before the subscription response"
                );
                let (_, query) = request_target(&head).split_once('?').unwrap_or_default();
                let session_ids: Vec<_> = url::form_urlencoded::parse(query.as_bytes())
                    .filter_map(|(key, value)| (key == "session_id").then_some(value))
                    .collect();
                assert_eq!(session_ids, [SESSION_ID], "{head}");
                if matches!(gateway.scenario, Scenario::InfoFails) {
                    (
                        "404 Not Found",
                        r#"{"detail":"session not found"}"#.to_string(),
                    )
                } else {
                    let first_call = gateway.info_calls.fetch_add(1, Ordering::Relaxed) == 0;
                    ("200 OK", session_info_payload(gateway.scenario, first_call))
                }
            }
            "/api/session/get" => {
                let (_, query) = request_target(&head).split_once('?').unwrap_or_default();
                let session_ids: Vec<_> = url::form_urlencoded::parse(query.as_bytes())
                    .filter_map(|(key, value)| (key == "session_id").then_some(value))
                    .collect();
                assert_eq!(session_ids, [SESSION_ID], "{head}");
                ("200 OK", session_get_payload())
            }
            _ => ("200 OK", "{}".to_string()),
        };
        if send_response(&mut stream, status, &payload).await.is_err() {
            return;
        }
        match path {
            "/api/session/subscribe" => {
                gateway.subscription_answered.store(true, Ordering::Relaxed)
            }
            "/api/session/info" => gateway.info_sent.notify_one(),
            _ => {}
        }
    }
}

async fn drive_ws(mut ws: WebSocketStream<TcpStream>, gateway: Arc<WaitGateway>) {
    if send_connected(&mut ws, "fake").await.is_err() {
        return;
    }
    gateway.info_sent.notified().await;

    // Everything else is decided on the HTTP side: send no frame, let the socket
    // close when `wing wait` exits (`wait_for_ws_disconnect` ends on EOF).
    if gateway.scenario.sends_ws_frame() {
        let frame = match gateway.scenario {
            Scenario::OversizedFrame => "x".repeat(FRAME_LIMIT + 1),
            Scenario::TurnResult => format!(
                r#"{{"type":"turn_result","subtype":"success","is_error":false,"result":"all good","num_turns":1,"duration_ms":12,"session_id":"{SESSION_ID}","created_at":"2026-01-01T00:00:00+00:00","request_id":"r"}}"#
            ),
            _ => unreachable!("only the two frame scenarios reach this"),
        };
        let _ = ws.send(Message::Text(frame.into())).await;
    }
    wait_for_ws_disconnect(ws).await;
}

// ============================================================
// Test harness
// ============================================================
/// Bind a port, publish it in a scratch `WING_HOME`, serve `scenario` there.
async fn start_gateway(scenario: Scenario, tag: &str) -> (PathBuf, u16) {
    let gateway = Arc::new(WaitGateway {
        scenario,
        subscription_answered: AtomicBool::new(false),
        info_sent: Notify::new(),
        info_calls: AtomicUsize::new(0),
    });
    start_fake_gateway("wing-e2e", tag, gateway, handle_conn).await
}

#[tokio::test]
async fn wait_fails_fast_with_reason_and_logs_when_stream_dies() {
    let (home, _port) = start_gateway(Scenario::OversizedFrame, "wait-fail-fast").await;

    let child = wing_command(&["wait", SESSION_ID, "--timeout", "300"], &home)
        .spawn()
        .unwrap();

    // A 300s timeout would mean "spun until the deadline"; the process must
    // exit on its own long before that.
    let output = match tokio::time::timeout(RUN_TIMEOUT, child.wait_with_output()).await {
        Ok(result) => result.unwrap(),
        Err(_) => panic!(
            "`wing wait` did not exit after the event stream died — expected fail-fast, \
             got a spinning / timing-out process"
        ),
    };

    // 1. Non-zero exit.
    let stderr = String::from_utf8_lossy(&output.stderr).to_string();
    assert!(
        !output.status.success(),
        "expected failure exit code, got {:?}\nstderr: {stderr}",
        output.status,
    );

    // 2. stderr names the cause (frame limit) and the pending session.
    assert!(
        stderr.contains("gateway event stream closed"),
        "stderr must explain the dead stream: {stderr}"
    );
    assert!(
        stderr.contains(&FRAME_LIMIT.to_string()),
        "stderr must carry the frame-limit numbers: {stderr}"
    );
    assert!(
        stderr.contains(SESSION_ID),
        "stderr must name the sessions still pending: {stderr}"
    );

    // 3. The subcommand initialized logging — the read-task failure landed in
    //    the very same file the TUI / stdio use.
    let logs_dir = home.join("tui").join("logs");
    let files: Vec<PathBuf> = std::fs::read_dir(&logs_dir)
        .unwrap_or_else(|e| {
            panic!(
                "no log dir at {}: {e}\nstderr: {stderr}",
                logs_dir.display()
            )
        })
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.path())
        .collect();
    assert_eq!(files.len(), 1, "expected one log file, got {files:?}");
    let log_name = files[0].file_name().unwrap().to_string_lossy().to_string();
    assert!(
        log_name.starts_with("wing_") && log_name.ends_with(".log"),
        "log naming must match the TUI convention: {log_name}"
    );
    let log = std::fs::read_to_string(&files[0]).unwrap();
    // The default filter is `wing=warn`, so INFO startup lines are absent by
    // design — the read-task failure below is exactly what used to vanish.
    assert!(
        log.contains("WebSocket read error"),
        "log must capture the read-task failure: {log}"
    );
    assert!(
        log.contains(&FRAME_LIMIT.to_string()),
        "log must carry the frame-limit numbers: {log}"
    );

    let _ = std::fs::remove_dir_all(&home);
}

/// Non-regression: a normal `TurnResult` still completes the wait successfully.
#[tokio::test]
async fn wait_succeeds_when_turn_result_arrives() {
    let (home, _port) = start_gateway(Scenario::TurnResult, "wait-success").await;

    let child = wing_command(&["wait", SESSION_ID, "--timeout", "30", "--json"], &home)
        .spawn()
        .unwrap();

    let output = tokio::time::timeout(RUN_TIMEOUT, child.wait_with_output())
        .await
        .expect("`wing wait` must exit once the session is done")
        .unwrap();

    let stdout = String::from_utf8_lossy(&output.stdout).to_string();
    assert!(
        output.status.success(),
        "expected success, got {:?}\nstdout: {stdout}\nstderr: {}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        stdout.contains("\"subtype\":\"success\""),
        "wait output must carry the turn result: {stdout}"
    );
    assert!(
        stdout.contains(SESSION_ID),
        "wait output must name the session: {stdout}"
    );
    let response: serde_json::Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(response["results"][0]["result"], "all good");

    let _ = std::fs::remove_dir_all(&home);
}

/// Already-idle + last closed turn failed: the idle exit must read
/// `last_turn_subtype` off `/api/session/info` instead of writing the `success`
/// constant (subtype / is_error / exit code / `last_turn_end` — all four were
/// red before the mirror carried the field, and the exit code was 0).
///
/// `--timeout 5` + `run_wing`'s 30s cap keep the red state from hanging: a
/// broken idle exit either answers immediately (wrong verdict) or times out
/// short, never spins for the 600s default.
#[tokio::test]
async fn already_idle_error_session_reports_the_real_outcome() {
    let (home, _port) = start_gateway(Scenario::AlreadyIdleError, "wait-idle-error").await;

    let (code, stdout, stderr) =
        run_wing(&["wait", SESSION_ID, "--timeout", "5", "--json"], &home).await;
    let response: serde_json::Value = serde_json::from_str(&stdout).unwrap_or_else(|e| {
        panic!("wait --json must print one object: {e}\nstdout: {stdout}\nstderr: {stderr}")
    });
    let result = &response["results"][0];

    assert_eq!(result["status"], "idle", "{stdout}");
    assert_eq!(
        result["subtype"], "error_during_execution",
        "the idle exit must report the gateway's last closed turn, not a constant: {stdout}"
    );
    assert_eq!(
        result["is_error"], true,
        "an error_during_execution turn is an error: {stdout}"
    );
    assert_eq!(
        code, 1,
        "the exit code follows is_error — an already-idle error session must exit 1\nstdout: {stdout}\nstderr: {stderr}"
    );
    assert_eq!(
        result["last_turn_end"], IDLE_TURN_END,
        "the idle exit must echo when that outcome closed: {stdout}"
    );
    // The best-effort result still comes from the session history.
    assert_eq!(result["result"], "the last closed turn", "{stdout}");

    // The human surface carries the same verdict + timestamp (the text renderer
    // is a separate code path from `--json`).
    let (text_code, text_out, _) = run_wing(&["wait", SESSION_ID, "--timeout", "5"], &home).await;
    assert_eq!(text_code, 1, "{text_out}");
    assert!(
        text_out.contains("subtype:       error_during_execution"),
        "text output must name the verdict: {text_out}"
    );
    assert!(
        text_out.contains(&format!("last_turn_end: {IDLE_TURN_END}")),
        "text output must carry the closing timestamp: {text_out}"
    );

    let _ = std::fs::remove_dir_all(&home);
}

/// Non-regression for the other half: an already-idle session whose last closed
/// turn succeeded still reports `success` and exits 0 (and echoes
/// `last_turn_end` like every idle exit).
#[tokio::test]
async fn already_idle_success_session_stays_a_success() {
    let (home, _port) = start_gateway(Scenario::AlreadyIdleSuccess, "wait-idle-success").await;

    let (code, stdout, stderr) =
        run_wing(&["wait", SESSION_ID, "--timeout", "5", "--json"], &home).await;
    let response: serde_json::Value = serde_json::from_str(&stdout).unwrap_or_else(|e| {
        panic!("wait --json must print one object: {e}\nstdout: {stdout}\nstderr: {stderr}")
    });
    let result = &response["results"][0];

    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
    assert_eq!(result["subtype"], "success", "{stdout}");
    assert_eq!(result["is_error"], false, "{stdout}");
    assert_eq!(result["last_turn_end"], IDLE_TURN_END, "{stdout}");

    let _ = std::fs::remove_dir_all(&home);
}

/// The **other** idle exit: the session is `working` at the initial status check
/// and turns `idle` (with an error verdict) while the 1 Hz poll is running. No
/// WS frame is ever sent, so the poll arm is the only path that can finish this
/// wait — without this scenario the second copy of the idle logic had no test.
#[tokio::test]
async fn polled_idle_session_reports_the_real_outcome() {
    let (home, _port) = start_gateway(Scenario::PollToIdleError, "wait-poll-idle").await;

    let (code, stdout, stderr) =
        run_wing(&["wait", SESSION_ID, "--timeout", "10", "--json"], &home).await;
    let response: serde_json::Value = serde_json::from_str(&stdout).unwrap_or_else(|e| {
        panic!("wait --json must print one object: {e}\nstdout: {stdout}\nstderr: {stderr}")
    });
    let result = &response["results"][0];

    assert_eq!(result["status"], "idle", "{stdout}");
    assert_eq!(
        result["subtype"], "error_during_execution",
        "the poll exit must report the gateway's last closed turn: {stdout}"
    );
    assert_eq!(result["is_error"], true, "{stdout}");
    assert_eq!(code, 1, "stdout: {stdout}\nstderr: {stderr}");
    assert_eq!(result["last_turn_end"], IDLE_TURN_END, "{stdout}");

    let _ = std::fs::remove_dir_all(&home);
}

/// A wait that never finishes: `status=timeout`, exit 1 — and no `last_turn_end`
/// (the key is absent, not an explicit null: only the idle exits know one).
#[tokio::test]
async fn timeout_exit_carries_no_last_turn_end() {
    let (home, _port) = start_gateway(Scenario::NeverFinishes, "wait-timeout").await;

    let (code, stdout, stderr) =
        run_wing(&["wait", SESSION_ID, "--timeout", "1", "--json"], &home).await;
    let response: serde_json::Value = serde_json::from_str(&stdout).unwrap_or_else(|e| {
        panic!("wait --json must print one object: {e}\nstdout: {stdout}\nstderr: {stderr}")
    });
    let result = &response["results"][0];

    assert_eq!(result["status"], "timeout", "{stdout}");
    assert_eq!(result["subtype"], "timeout", "{stdout}");
    assert_eq!(code, 1, "stdout: {stdout}\nstderr: {stderr}");
    assert!(
        result.get("last_turn_end").is_none(),
        "only the idle exits carry last_turn_end: {stdout}"
    );

    let _ = std::fs::remove_dir_all(&home);
}

/// `/api/session/info` fails (404 — the session is not in memory): the wait
/// reports its unknown-session error exit instead of hanging, and carries no
/// `last_turn_end`.
#[tokio::test]
async fn info_failure_reports_the_unknown_exit() {
    let (home, _port) = start_gateway(Scenario::InfoFails, "wait-info-fail").await;

    let (code, stdout, stderr) =
        run_wing(&["wait", SESSION_ID, "--timeout", "5", "--json"], &home).await;
    let response: serde_json::Value = serde_json::from_str(&stdout).unwrap_or_else(|e| {
        panic!("wait --json must print one object: {e}\nstdout: {stdout}\nstderr: {stderr}")
    });
    let result = &response["results"][0];

    assert_eq!(result["status"], "unknown", "{stdout}");
    assert_eq!(result["subtype"], "error", "{stdout}");
    assert_eq!(result["is_error"], true, "{stdout}");
    assert_eq!(code, 1, "stdout: {stdout}\nstderr: {stderr}");
    assert!(
        result.get("last_turn_end").is_none(),
        "the error exit has no closing timestamp: {stdout}"
    );

    let _ = std::fs::remove_dir_all(&home);
}
