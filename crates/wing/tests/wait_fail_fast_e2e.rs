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
//! Plus the HTTP arm of the hybrid wait: the initial status probe and the 1 Hz
//! safety net both ask the lightweight `/api/session/status` (never the
//! 45-field `/api/session/info` snapshot), and an idle exit reports the last
//! closed turn's verdict (`last_turn_subtype` / `last_turn_end`).
//!
//! These tests drive the real binary against a minimal in-process HTTP + WS
//! server: one stream dies with an oversized frame (exactly what a >16 MiB
//! `sync_session` payload does), another delivers a normal `TurnResult`, and the
//! rest are decided on the HTTP side.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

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

/// How long the "hanging" probes sleep before answering: far past `--timeout 2`
/// (that is the point) and far inside the client's 60 s request timeout.
const SLOW_HTTP: Duration = Duration::from_secs(5);

/// What the fake gateway does once the client is subscribed.
#[derive(Clone, Copy)]
enum Scenario {
    /// Kill the client's read task with a frame one byte over the limit.
    OversizedFrame,
    /// Deliver a normal turn completion.
    TurnResult,
    /// The session is already `idle` and its last closed turn failed:
    /// `/api/session/status` carries `last_turn_subtype: error_during_execution`.
    AlreadyIdleError,
    /// Same, but the last closed turn succeeded (`last_turn_subtype: success`).
    AlreadyIdleSuccess,
    /// `working` at the initial check, `idle` + an error verdict afterwards — the
    /// 1 Hz poll exit is the only path that can finish this wait (no WS frame).
    PollToIdleError,
    /// `working` on the first probe, `idle` from the second one on — the wait is
    /// completed by the 1 Hz safety net alone (no WS outcome is ever sent).
    PollFindsIdle,
    /// Stays `working` forever with no WS frame: the wait must time out.
    NeverFinishes,
    /// The status probe answers 404 — what a gateway that predates the endpoint
    /// does, and what a session that is not in memory looks like: the wait's
    /// unknown-session error exit.
    StatusNotFound,
    /// `working` on the first probe, then every later probe hangs for
    /// [`SLOW_HTTP`] before answering — the wait's own deadline has to end it.
    SlowStatus,
    /// `working` on the first probe, `idle` afterwards, but the idle exit's
    /// `GET /api/session/get` hangs for [`SLOW_HTTP`]: the poll sweep is dropped
    /// inside `idle_result`, and the session must still be accounted for.
    IdleThenSlowGet,
}

struct WaitGateway {
    scenario: Scenario,
    subscription_answered: AtomicBool,
    /// Fired once the client has probed the session: the WS outcome is only
    /// delivered after that, so the two paths cannot race.
    probed: Notify,
    /// `GET /api/session/status` calls — the lightweight endpoint the 1 Hz
    /// safety net polls.
    status_calls: AtomicUsize,
    /// `GET /api/session/info` calls — must stay 0. Rebuilding the 45-field
    /// snapshot per pending session per second is exactly what the lightweight
    /// endpoint exists to stop.
    info_calls: AtomicUsize,
    /// `GET /api/session/get` calls — the history fetch an idle exit makes. It
    /// is the await the deadline can drop mid-`idle_result`, so the tests that
    /// claim to exercise that path have to see it happen.
    get_calls: AtomicUsize,
}

/// The tail `/api/session/status` carries for a closed turn.
fn closed_turn(subtype: &str) -> String {
    format!(r#","last_turn_end":"{IDLE_TURN_END}","last_turn_subtype":"{subtype}""#)
}

/// The tail for a session that is still working (never closed a turn).
const OPEN_TURN: &str = r#","last_turn_end":null,"last_turn_subtype":null"#;

/// `/api/session/status` stub: `working` while a WS outcome is still pending, or
/// `idle` with the last closed turn's `last_turn_subtype` / `last_turn_end`.
fn session_status_payload(scenario: Scenario, call: usize) -> String {
    let (status, last_turn) = match scenario {
        Scenario::AlreadyIdleError => ("idle", closed_turn("error_during_execution")),
        Scenario::AlreadyIdleSuccess => ("idle", closed_turn("success")),
        // First check sees the session working; the poll sees it closed.
        Scenario::PollToIdleError if call > 1 => ("idle", closed_turn("error_during_execution")),
        // `last_turn_*` stays null: this fake session never closed a turn.
        Scenario::PollFindsIdle if call > 1 => ("idle", OPEN_TURN.to_string()),
        Scenario::IdleThenSlowGet if call > 1 => ("idle", OPEN_TURN.to_string()),
        _ => ("working", OPEN_TURN.to_string()),
    };
    format!(r#"{{"session_id":"{SESSION_ID}","status":"{status}"{last_turn}}}"#)
}

/// `/api/session/get` stub: the idle exits call it to pick a best-effort
/// `result` (the last assistant message with text).
fn session_get_payload() -> String {
    format!(
        r#"{{"session_id":"{SESSION_ID}","name":null,"template_name":null,"workspace":null,"status":"idle","messages":[{{"role":"user","content":"go"}},{{"role":"assistant","content":"the last closed turn"}}],"agent":null}}"#
    )
}

/// `?session_id=<id>` on the probe — the client must name the session it asks about.
fn assert_session_id_query(head: &str) {
    let (_, query) = request_target(head).split_once('?').unwrap_or_default();
    let session_ids: Vec<_> = url::form_urlencoded::parse(query.as_bytes())
        .filter_map(|(key, value)| (key == "session_id").then_some(value))
        .collect();
    assert_eq!(session_ids, [SESSION_ID], "{head}");
}

/// The polling really only hit the lightweight endpoint.
fn assert_light_probes_only(gateway: &WaitGateway) {
    assert!(
        gateway.status_calls.load(Ordering::Relaxed) >= 1,
        "`wing wait` must probe /api/session/status"
    );
    assert_eq!(
        gateway.info_calls.load(Ordering::Relaxed),
        0,
        "`wing wait` must not poll /api/session/info (the full snapshot)"
    );
}

/// `common::e2e::send_json` 固定回 200；这里要带状态行（`StatusNotFound` 的 404）。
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

        // 状态行 + body：`StatusNotFound` 要一次真实的 404（不在内存的会话）。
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
                // `wing wait` reads only `TurnResult`, so its subscription asks for
                // live events only and narrows the stream to that one type: no
                // `sync_session` snapshot (up to 2.4 MB), no reasoning /
                // tool_call_stream increments.
                //
                // The two keys are spelled out literally on purpose — the other
                // half of this cross-language pair is the Python side that accepts
                // them: `TestSessionSubscribe` in
                // `libs/core/tests/test_gateway_http.py`. Rename either one and
                // only that pair goes red.
                assert_eq!(request["replay"], false, "wait must not replay: {request}");
                assert_eq!(
                    request["kinds"],
                    serde_json::json!(["turn_result"]),
                    "wait must narrow the live stream to turn_result: {request}"
                );
                ("200 OK", "{}".to_string())
            }
            "/api/session/status" => {
                assert!(
                    gateway.subscription_answered.load(Ordering::Relaxed),
                    "the status probe arrived before the subscription response"
                );
                assert_session_id_query(&head);
                let calls = gateway.status_calls.fetch_add(1, Ordering::Relaxed) + 1;
                if matches!(gateway.scenario, Scenario::StatusNotFound) {
                    // What a gateway that predates the endpoint answers.
                    (
                        "404 Not Found",
                        r#"{"detail":"session not found"}"#.to_string(),
                    )
                } else {
                    if matches!(gateway.scenario, Scenario::SlowStatus) && calls > 1 {
                        // One hanging probe: `wing wait --timeout 2` used to sit
                        // here until the client's own 60 s request timeout.
                        tokio::time::sleep(SLOW_HTTP).await;
                    }
                    ("200 OK", session_status_payload(gateway.scenario, calls))
                }
            }
            // Served on purpose: if `wing wait` ever regresses to the full
            // snapshot the counter assertion fails fast on the spot instead of
            // the run parking until the timeout.
            "/api/session/info" => {
                gateway.info_calls.fetch_add(1, Ordering::Relaxed);
                (
                    "200 OK",
                    r#"{"model":"test","api_url":"http://x","tools":[],"total_tokens":0,"context_window_tokens":1,"thinking":false,"reasoning_effort":null,"yolo":false,"session_name":null,"status":"working","context_stats":{"message_count":0,"total_tokens":0}}"#.to_string(),
                )
            }
            "/api/session/get" => {
                assert_session_id_query(&head);
                gateway.get_calls.fetch_add(1, Ordering::Relaxed);
                if matches!(gateway.scenario, Scenario::IdleThenSlowGet) {
                    // Hangs past the deadline: the idle exit reads this inside
                    // the same `timeout_at(deadline, …)` budget as the probe.
                    tokio::time::sleep(SLOW_HTTP).await;
                }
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
            // Either probe releases the WS outcome: a wrong endpoint then shows
            // up as a failed counter assertion, not as a hang.
            "/api/session/status" | "/api/session/info" => gateway.probed.notify_one(),
            _ => {}
        }
    }
}

async fn drive_ws(mut ws: WebSocketStream<TcpStream>, gateway: Arc<WaitGateway>) {
    if send_connected(&mut ws, "fake").await.is_err() {
        return;
    }
    gateway.probed.notified().await;

    // Everything else is decided on the HTTP side: send no frame, let the socket
    // close when `wing wait` exits (`wait_for_ws_disconnect` ends on EOF).
    let frame = match gateway.scenario {
        Scenario::OversizedFrame => "x".repeat(FRAME_LIMIT + 1),
        Scenario::TurnResult => format!(
            r#"{{"type":"turn_result","subtype":"success","is_error":false,"result":"all good","num_turns":1,"duration_ms":12,"session_id":"{SESSION_ID}","created_at":"2026-01-01T00:00:00+00:00","request_id":"r"}}"#
        ),
        Scenario::AlreadyIdleError
        | Scenario::AlreadyIdleSuccess
        | Scenario::PollToIdleError
        | Scenario::PollFindsIdle
        | Scenario::NeverFinishes
        | Scenario::StatusNotFound
        | Scenario::SlowStatus
        | Scenario::IdleThenSlowGet => {
            wait_for_ws_disconnect(ws).await;
            return;
        }
    };
    let _ = ws.send(Message::Text(frame.into())).await;
    wait_for_ws_disconnect(ws).await;
}

// ============================================================
// Test harness
// ============================================================
/// Bind a port, publish it in a scratch `WING_HOME`, serve `scenario` there.
async fn start_gateway(scenario: Scenario, tag: &str) -> (PathBuf, u16, Arc<WaitGateway>) {
    let gateway = Arc::new(WaitGateway {
        scenario,
        subscription_answered: AtomicBool::new(false),
        probed: Notify::new(),
        status_calls: AtomicUsize::new(0),
        info_calls: AtomicUsize::new(0),
        get_calls: AtomicUsize::new(0),
    });
    let (home, port) = start_fake_gateway("wing-e2e", tag, gateway.clone(), handle_conn).await;
    (home, port, gateway)
}

#[tokio::test]
async fn wait_fails_fast_with_reason_and_logs_when_stream_dies() {
    let (home, _port, gateway) = start_gateway(Scenario::OversizedFrame, "wait-fail-fast").await;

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

    // 4. The initial status check was the lightweight probe, nothing else.
    assert_light_probes_only(&gateway);

    let _ = std::fs::remove_dir_all(&home);
}

/// Non-regression: a normal `TurnResult` still completes the wait successfully.
#[tokio::test]
async fn wait_succeeds_when_turn_result_arrives() {
    let (home, _port, gateway) = start_gateway(Scenario::TurnResult, "wait-success").await;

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

    // Every poll in the 1 Hz safety net — and the initial check — asked the
    // lightweight endpoint; the full snapshot was never rebuilt.
    assert_light_probes_only(&gateway);

    let _ = std::fs::remove_dir_all(&home);
}

/// Already-idle + last closed turn failed: the idle exit must read
/// `last_turn_subtype` off `/api/session/status` instead of writing the `success`
/// constant (subtype / is_error / exit code / `last_turn_end` — all four were
/// red before the mirror carried the field, and the exit code was 0).
///
/// `--timeout 5` + `run_wing`'s 30s cap keep the red state from hanging: a
/// broken idle exit either answers immediately (wrong verdict) or times out
/// short, never spins for the 600s default.
#[tokio::test]
async fn already_idle_error_session_reports_the_real_outcome() {
    let (home, _port, gateway) = start_gateway(Scenario::AlreadyIdleError, "wait-idle-error").await;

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

    assert_light_probes_only(&gateway);

    let _ = std::fs::remove_dir_all(&home);
}

/// Non-regression for the other half: an already-idle session whose last closed
/// turn succeeded reports `success` and exits 0, echoes `last_turn_end` like
/// every idle exit, and ends the wait right off the initial status probe (no WS
/// outcome, no polling).
#[tokio::test]
async fn already_idle_success_session_stays_a_success() {
    let (home, _port, gateway) =
        start_gateway(Scenario::AlreadyIdleSuccess, "wait-idle-success").await;

    let (code, stdout, stderr) =
        run_wing(&["wait", SESSION_ID, "--timeout", "5", "--json"], &home).await;
    let response: serde_json::Value = serde_json::from_str(&stdout).unwrap_or_else(|e| {
        panic!("wait --json must print one object: {e}\nstdout: {stdout}\nstderr: {stderr}")
    });
    let result = &response["results"][0];

    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
    assert_eq!(result["session_id"], SESSION_ID, "{stdout}");
    assert_eq!(result["status"], "idle", "{stdout}");
    assert_eq!(result["subtype"], "success", "{stdout}");
    assert_eq!(result["is_error"], false, "{stdout}");
    assert_eq!(result["last_turn_end"], IDLE_TURN_END, "{stdout}");
    // The best-effort result comes from the session history (`/api/session/get`).
    assert_eq!(result["result"], "the last closed turn", "{stdout}");
    assert_eq!(result["num_messages"], 2, "{stdout}");
    assert_light_probes_only(&gateway);

    let _ = std::fs::remove_dir_all(&home);
}

/// The **other** idle exit: the session is `working` at the initial status check
/// and turns `idle` (with an error verdict) while the 1 Hz poll is running. No
/// WS frame is ever sent, so the poll arm is the only path that can finish this
/// wait — without this scenario the second copy of the idle logic had no test.
#[tokio::test]
async fn polled_idle_session_reports_the_real_outcome() {
    let (home, _port, gateway) = start_gateway(Scenario::PollToIdleError, "wait-poll-idle").await;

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
    assert!(
        gateway.status_calls.load(Ordering::Relaxed) >= 2,
        "the poll has to see the transition (initial check + at least one tick)"
    );
    assert_light_probes_only(&gateway);

    let _ = std::fs::remove_dir_all(&home);
}

/// The 1 Hz safety net alone finishes the wait: `working` at the initial check,
/// `idle` from the next probe on, and no WS outcome is ever delivered. This is
/// the starvation protection the cadence exists for.
///
/// The fake session never closed a turn (`last_turn_*` stays null), so the idle
/// exit falls back to `success` — the same answer the poll reported before the
/// last-turn mirror existed.
#[tokio::test]
async fn wait_is_completed_by_the_polling_safety_net() {
    let (home, _port, gateway) =
        start_gateway(Scenario::PollFindsIdle, "wait-poll-finds-idle").await;

    let (code, stdout, stderr) =
        run_wing(&["wait", SESSION_ID, "--timeout", "30", "--json"], &home).await;
    assert_eq!(
        code, 0,
        "the 1 Hz poll must complete the wait without a WS outcome\nstdout: {stdout}\nstderr: {stderr}"
    );
    let response: serde_json::Value = serde_json::from_str(&stdout).unwrap();
    let result = &response["results"][0];
    assert_eq!(result["status"], "idle", "{stdout}");
    assert_eq!(result["subtype"], "success", "{stdout}");
    assert_eq!(result["is_error"], false, "{stdout}");
    assert!(
        result.get("last_turn_end").is_none(),
        "a session that never closed a turn has no last_turn_end: {stdout}"
    );
    assert!(
        gateway.status_calls.load(Ordering::Relaxed) >= 2,
        "the poll has to see the transition (initial check + at least one tick)"
    );
    assert_light_probes_only(&gateway);

    let _ = std::fs::remove_dir_all(&home);
}

/// A wait that never finishes: `status=timeout`, exit 1 — and no `last_turn_end`
/// (the key is absent, not an explicit null: only the idle exits know one).
#[tokio::test]
async fn timeout_exit_carries_no_last_turn_end() {
    let (home, _port, gateway) = start_gateway(Scenario::NeverFinishes, "wait-timeout").await;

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
    assert_light_probes_only(&gateway);

    let _ = std::fs::remove_dir_all(&home);
}

/// The status probe answers 404 (a gateway that predates the endpoint, or a
/// session that is not in memory). The initial check reports it as that
/// session's failure — `status: unknown`, no `last_turn_end` — and the process
/// exits: it must not fall back to `/api/session/info` and it must not spin on
/// the 1 Hz poll.
#[tokio::test]
async fn wait_fails_fast_when_the_gateway_lacks_the_status_endpoint() {
    let (home, _port, gateway) = start_gateway(Scenario::StatusNotFound, "wait-no-status").await;

    // A 300 s timeout would mean "polled a 404 until the deadline": `run_wing`
    // panics at 30 s instead.
    let (code, stdout, stderr) =
        run_wing(&["wait", SESSION_ID, "--timeout", "300", "--json"], &home).await;
    let response: serde_json::Value = serde_json::from_str(&stdout).unwrap_or_else(|e| {
        panic!("wait --json must print one object: {e}\nstdout: {stdout}\nstderr: {stderr}")
    });
    let result = &response["results"][0];

    assert_eq!(
        code, 1,
        "a 404 probe is a failed wait\nstdout: {stdout}\nstderr: {stderr}"
    );
    assert_eq!(result["status"], "unknown", "{stdout}");
    assert_eq!(result["subtype"], "error", "{stdout}");
    assert_eq!(result["is_error"], true, "{stdout}");
    assert!(
        result.get("last_turn_end").is_none(),
        "the error exit has no closing timestamp: {stdout}"
    );
    let detail = result["result"].as_str().unwrap_or_default();
    assert!(
        detail.contains("failed to get session status"),
        "the failure must name what was probed: {detail}"
    );
    assert!(
        detail.contains("404"),
        "the failure must carry the status code: {detail}"
    );
    assert_eq!(
        gateway.status_calls.load(Ordering::Relaxed),
        1,
        "the initial check fails the session once — there is no retry loop"
    );
    assert_eq!(gateway.info_calls.load(Ordering::Relaxed), 0);

    let _ = std::fs::remove_dir_all(&home);
}

/// Parse the `--json` object out of a run, or fail with both streams.
fn wait_output(stdout: &str, stderr: &str) -> serde_json::Value {
    serde_json::from_str(stdout).unwrap_or_else(|e| {
        panic!("wait --json must print one object: {e}\nstdout: {stdout}\nstderr: {stderr}")
    })
}

/// The common floor for every scenario: **every requested session has a row**,
/// exactly once. A row that falls out of `results` is worse than a wrong
/// verdict — `--json` callers index the output by session id.
fn assert_every_session_accounted_for(
    response: &serde_json::Value,
    requested: &[&str],
    stdout: &str,
) {
    let results = response["results"]
        .as_array()
        .unwrap_or_else(|| panic!("results must be an array: {stdout}"));
    assert_eq!(
        results.len(),
        requested.len(),
        "one result per requested session: {stdout}"
    );
    let mut got: Vec<&str> = results
        .iter()
        .map(|r| r["session_id"].as_str().unwrap_or_default())
        .collect();
    got.sort_unstable();
    let mut want = requested.to_vec();
    want.sort_unstable();
    assert_eq!(
        got, want,
        "the result set must be exactly the requested sessions: {stdout}"
    );
}

/// `--timeout N` is the whole budget, and the loop must notice the clock even
/// while a probe is in flight. A status probe that hangs (here 5 s; the client's
/// own request timeout is 60 s) used to hold the wait open past `--timeout 2` —
/// the deadline was only checked between arms.
#[tokio::test]
async fn slow_status_probe_cannot_outrun_the_timeout() {
    let (home, _port, gateway) = start_gateway(Scenario::SlowStatus, "wait-slow-status").await;

    let started = tokio::time::Instant::now();
    let (code, stdout, stderr) =
        run_wing(&["wait", SESSION_ID, "--timeout", "2", "--json"], &home).await;
    let elapsed = started.elapsed();

    let response = wait_output(&stdout, &stderr);
    assert_every_session_accounted_for(&response, &[SESSION_ID], &stdout);
    let result = &response["results"][0];
    assert_eq!(result["status"], "timeout", "{stdout}");
    assert_eq!(result["subtype"], "timeout", "{stdout}");
    assert_eq!(result["is_error"], true, "{stdout}");
    assert_eq!(code, 1, "stdout: {stdout}\nstderr: {stderr}");
    assert!(
        elapsed <= Duration::from_secs(2) + Duration::from_millis(1500),
        "`--timeout 2` must end at 2s + cleanup, took {elapsed:?}"
    );
    // The path this test exists for: the second probe really was issued (and
    // was still hanging when the deadline dropped it). Without this the case
    // would silently degrade into a plain "never answered" timeout whenever the
    // 1 Hz tick happened to miss the 2 s window.
    assert!(
        gateway.status_calls.load(Ordering::Relaxed) >= 2,
        "the slow probe has to have been in flight"
    );

    let _ = std::fs::remove_dir_all(&home);
}

/// The poll arm's **cancel point**: the session turns `idle` while the 1 Hz
/// sweep is running, and the idle exit's `GET /api/session/get` hangs past the
/// deadline. The sweep runs inside `timeout_at(deadline, …)`, so that future is
/// dropped mid-`idle_result` — and the session must still show up in `results`:
/// the id only leaves `pending` *after* the await, so `mark_timeouts` still sees
/// it. Writing `pending.remove` before the await would drop the session from the
/// output entirely.
#[tokio::test]
async fn idle_exit_dropped_at_the_deadline_still_accounts_for_the_session() {
    let (home, _port, gateway) =
        start_gateway(Scenario::IdleThenSlowGet, "wait-idle-slow-get").await;

    let started = tokio::time::Instant::now();
    let (code, stdout, stderr) =
        run_wing(&["wait", SESSION_ID, "--timeout", "2", "--json"], &home).await;
    let elapsed = started.elapsed();

    let response = wait_output(&stdout, &stderr);
    assert_every_session_accounted_for(&response, &[SESSION_ID], &stdout);
    let result = &response["results"][0];
    assert_eq!(result["session_id"], SESSION_ID, "{stdout}");
    assert_eq!(result["status"], "timeout", "{stdout}");
    assert_eq!(result["subtype"], "timeout", "{stdout}");
    assert_eq!(result["is_error"], true, "{stdout}");
    assert_eq!(code, 1, "stdout: {stdout}\nstderr: {stderr}");
    assert!(
        elapsed <= Duration::from_secs(2) + Duration::from_millis(1500),
        "`--timeout 2` must end at 2s + cleanup, took {elapsed:?}"
    );
    // The path this test exists for: the poll saw `idle` and entered
    // `idle_result`'s `fetch_last_result` — the await the deadline drops. Skip
    // the tick and the case would pass without ever reaching that drop.
    assert!(
        gateway.status_calls.load(Ordering::Relaxed) >= 2,
        "the poll has to have seen the session turn idle"
    );
    assert_eq!(
        gateway.get_calls.load(Ordering::Relaxed),
        1,
        "the idle exit's history fetch must have been issued (and then dropped)"
    );

    let _ = std::fs::remove_dir_all(&home);
}

/// `--timeout 0` is a budget that is already spent: the wait answers `timeout`
/// for every session instead of running the loop (the loop top and the
/// `sleep_until` arm both see an elapsed deadline), and still accounts for all
/// of them.
#[tokio::test]
async fn zero_timeout_answers_timeout_without_polling() {
    let (home, _port, gateway) = start_gateway(Scenario::NeverFinishes, "wait-zero-timeout").await;

    let started = tokio::time::Instant::now();
    let (code, stdout, stderr) =
        run_wing(&["wait", SESSION_ID, "--timeout", "0", "--json"], &home).await;
    let elapsed = started.elapsed();

    let response = wait_output(&stdout, &stderr);
    assert_every_session_accounted_for(&response, &[SESSION_ID], &stdout);
    let result = &response["results"][0];
    assert_eq!(result["status"], "timeout", "{stdout}");
    assert_eq!(result["subtype"], "timeout", "{stdout}");
    assert_eq!(result["is_error"], true, "{stdout}");
    assert_eq!(code, 1, "stdout: {stdout}\nstderr: {stderr}");
    // At most the probe `timeout_at` polls once before noticing the elapsed
    // deadline — never a 1 Hz poll loop.
    assert!(
        gateway.status_calls.load(Ordering::Relaxed) <= 1,
        "a spent budget must not start polling"
    );
    assert!(
        elapsed <= Duration::from_secs(2),
        "a 0s budget must not wait, took {elapsed:?}"
    );

    let _ = std::fs::remove_dir_all(&home);
}
