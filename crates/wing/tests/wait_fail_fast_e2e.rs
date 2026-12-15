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
    send_connected, send_json, start_fake_gateway, upgrade_websocket, wait_for_ws_disconnect,
    wing_command,
};

/// The client's per-frame receive limit (tungstenite default).
const FRAME_LIMIT: usize = 16 * 1024 * 1024;

// A fake session that is "working" until the outcome is delivered over WS.
const SESSION_ID: &str = "20260101-000000-testtest";

/// What the fake gateway does once the client is subscribed.
#[derive(Clone, Copy)]
enum Scenario {
    /// Kill the client's read task with a frame one byte over the limit.
    OversizedFrame,
    /// Deliver a normal turn completion.
    TurnResult,
    /// The very first status probe already answers `idle`: `wing wait` ends off
    /// its initial check and never waits for a WS outcome.
    IdleAtStart,
    /// `working` on the first probe, `idle` from the second one on: the wait is
    /// completed by the 1 Hz safety net alone (no WS outcome is ever sent).
    PollFindsIdle,
    /// The status endpoint answers 404 — what a gateway that predates it does.
    StatusNotFound,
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

/// Answer with an arbitrary status code (`common::e2e::send_json` is the 200 helper).
async fn send_json_status(stream: &mut TcpStream, code: u16, payload: &str) -> std::io::Result<()> {
    let reason = if code == 404 { "Not Found" } else { "OK" };
    let response = format!(
        "HTTP/1.1 {code} {reason}\r\nContent-Type: application/json\r\n\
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

        let (code, payload): (u16, String) = match path {
            "/api/health" => (
                200,
                r#"{"service":"wing-gateway","status":"ok","version":"test","uptime":1}"#
                    .to_owned(),
            ),
            "/api/session/subscribe" => {
                let request: serde_json::Value = serde_json::from_slice(&body).unwrap();
                assert_eq!(request["session_id"], SESSION_ID);
                assert_eq!(header_value(&head, "x-client-id"), Some("fake"));
                (200, "{}".to_owned())
            }
            "/api/session/status" => {
                assert!(
                    gateway.subscription_answered.load(Ordering::Relaxed),
                    "the status probe arrived before the subscription response"
                );
                assert_session_id_query(&head);
                if matches!(gateway.scenario, Scenario::StatusNotFound) {
                    // What a gateway that predates the endpoint answers.
                    gateway.status_calls.fetch_add(1, Ordering::Relaxed);
                    (404, r#"{"detail":"Not Found"}"#.to_owned())
                } else {
                    let calls = gateway.status_calls.fetch_add(1, Ordering::Relaxed) + 1;
                    // Working until the WS outcome arrives — except where the HTTP
                    // arm is what finishes the wait (`last_turn_*` stays null: the
                    // fake session never closed a turn).
                    let status = match gateway.scenario {
                        Scenario::IdleAtStart => "idle",
                        Scenario::PollFindsIdle if calls > 1 => "idle",
                        _ => "working",
                    };
                    (
                        200,
                        format!(
                            r#"{{"session_id":"{SESSION_ID}","status":"{status}","last_turn_end":null,"last_turn_subtype":null}}"#
                        ),
                    )
                }
            }
            // Served on purpose: if `wing wait` ever regresses to the full
            // snapshot the counter assertion fails fast on the spot instead of
            // the run parking until the timeout.
            "/api/session/info" => {
                gateway.info_calls.fetch_add(1, Ordering::Relaxed);
                (200, r#"{"model":"test","api_url":"http://x","tools":[],"total_tokens":0,"context_window_tokens":1,"thinking":false,"reasoning_effort":null,"yolo":false,"session_name":null,"status":"working","context_stats":{"message_count":0,"total_tokens":0}}"#.to_owned())
            }
            _ => (200, "{}".to_owned()),
        };
        let sent = if code == 200 {
            send_json(&mut stream, &payload).await
        } else {
            send_json_status(&mut stream, code, &payload).await
        };
        if sent.is_err() {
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

    let frame = match gateway.scenario {
        Scenario::OversizedFrame => "x".repeat(FRAME_LIMIT + 1),
        Scenario::TurnResult => format!(
            r#"{{"type":"turn_result","subtype":"success","is_error":false,"result":"all good","num_turns":1,"duration_ms":12,"session_id":"{SESSION_ID}","created_at":"2026-01-01T00:00:00+00:00","request_id":"r"}}"#
        ),
        // The HTTP arm finishes these: there is no outcome to deliver — just
        // wait for the client to hang up.
        Scenario::IdleAtStart | Scenario::PollFindsIdle | Scenario::StatusNotFound => {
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

/// A gateway that predates `/api/session/status` answers 404. The initial check
/// reports it as that session's failure and the process exits — it must not fall
/// back to `/api/session/info` and it must not spin on the 1 Hz poll.
#[tokio::test]
async fn wait_fails_fast_when_the_gateway_lacks_the_status_endpoint() {
    let (home, _port, gateway) = start_gateway(Scenario::StatusNotFound, "wait-no-status").await;

    let child = wing_command(&["wait", SESSION_ID, "--timeout", "300", "--json"], &home)
        .spawn()
        .unwrap();

    // A 300 s timeout would mean "polled a 404 until the deadline".
    let output = tokio::time::timeout(RUN_TIMEOUT, child.wait_with_output())
        .await
        .expect("`wing wait` must give up as soon as the probe answers 404")
        .unwrap();

    let stdout = String::from_utf8_lossy(&output.stdout).to_string();
    assert!(
        !output.status.success(),
        "a 404 probe is a failed wait, got {:?}\nstdout: {stdout}",
        output.status
    );
    let response: serde_json::Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(response["results"][0]["is_error"], true);
    let result = response["results"][0]["result"].as_str().unwrap();
    assert!(
        result.contains("failed to get session status"),
        "the failure must name what was probed: {result}"
    );
    assert!(
        result.contains("404"),
        "the failure must carry the status code: {result}"
    );
    assert_eq!(
        gateway.status_calls.load(Ordering::Relaxed),
        1,
        "the initial check fails the session once — there is no retry loop"
    );
    assert_eq!(gateway.info_calls.load(Ordering::Relaxed), 0);

    let _ = std::fs::remove_dir_all(&home);
}

/// The 1 Hz safety net alone finishes the wait: `working` at the initial check,
/// `idle` from the next probe on, and no WS outcome is ever delivered. This is
/// the starvation protection the cadence exists for.
#[tokio::test]
async fn wait_is_completed_by_the_polling_safety_net() {
    let (home, _port, gateway) = start_gateway(Scenario::PollFindsIdle, "wait-poll-idle").await;

    let child = wing_command(&["wait", SESSION_ID, "--timeout", "30", "--json"], &home)
        .spawn()
        .unwrap();

    let output = tokio::time::timeout(RUN_TIMEOUT, child.wait_with_output())
        .await
        .expect("the 1 Hz poll must complete the wait without a WS outcome")
        .unwrap();

    let stdout = String::from_utf8_lossy(&output.stdout).to_string();
    assert!(
        output.status.success(),
        "expected success, got {:?}\nstdout: {stdout}\nstderr: {}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    let response: serde_json::Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(response["results"][0]["status"], "idle");
    assert!(
        gateway.status_calls.load(Ordering::Relaxed) >= 2,
        "the poll has to see the transition (initial check + at least one tick)"
    );
    assert_light_probes_only(&gateway);

    let _ = std::fs::remove_dir_all(&home);
}

/// Non-regression for the initial check: a session that is already `idle` on the
/// very first probe ends the wait right there (no WS outcome, no polling), and
/// that probe is the lightweight endpoint too.
#[tokio::test]
async fn wait_finishes_off_the_initial_status_probe() {
    let (home, _port, gateway) = start_gateway(Scenario::IdleAtStart, "wait-idle-at-start").await;

    let child = wing_command(&["wait", SESSION_ID, "--timeout", "30", "--json"], &home)
        .spawn()
        .unwrap();

    let output = tokio::time::timeout(RUN_TIMEOUT, child.wait_with_output())
        .await
        .expect("`wing wait` must exit as soon as the session is already idle")
        .unwrap();

    let stdout = String::from_utf8_lossy(&output.stdout).to_string();
    assert!(
        output.status.success(),
        "expected success, got {:?}\nstdout: {stdout}\nstderr: {}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    let response: serde_json::Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(response["results"][0]["session_id"], SESSION_ID);
    assert_eq!(response["results"][0]["status"], "idle");
    assert_eq!(response["results"][0]["subtype"], "success");
    assert_eq!(response["results"][0]["is_error"], false);
    // The fake gateway does not serve `/api/session/get` (`_ => "{}"`): the
    // best-effort result stays empty and `num_messages` stays 0.
    assert_eq!(response["results"][0]["result"], "");
    assert_eq!(response["results"][0]["num_messages"], 0);
    assert_light_probes_only(&gateway);

    let _ = std::fs::remove_dir_all(&home);
}
