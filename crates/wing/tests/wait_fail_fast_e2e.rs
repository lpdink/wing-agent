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
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use tokio::io::AsyncWriteExt;
use tokio::net::TcpStream;
use tokio::sync::{Notify, mpsc, oneshot};
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::protocol::{CloseFrame, frame::coding::CloseCode};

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
    /// `waiting` at the initial check and nothing on the socket: the session is
    /// blocked on an Ask, so `wing wait` must stop on `waiting` (not wait out
    /// `--timeout`). The fake gateway answers the backfill's snapshot subscribe
    /// with nothing, which is the degraded result (`wing asks <sid>`).
    WaitingStatus,
    /// Same `waiting` probe, but the backfill's snapshot subscribe is answered
    /// with a `sync_session` carrying the open ask: the rare path's detail — the
    /// `tool_call_id` to answer — comes off that snapshot.
    WaitingThenSnapshot,
    /// Same `waiting` probe, and the snapshot answers with **no** open ask: the
    /// ask was settled in the gap (answered / cancelled / expired), so the
    /// result must not send the caller to answer something that is gone.
    WaitingThenSettledSnapshot,
    /// `working` at the initial check, `waiting` from the next 1 Hz probe on:
    /// the poll arm is the path that sees the ask (no WS frame), and the
    /// backfill's snapshot names it.
    PollFindsWaiting,
    /// `working` at the initial check, then one live `ask` frame: the session
    /// does not settle on this wait's clock, and the `tool_call_id` to unblock
    /// it arrives with the frame.
    AskWhileWorking,
    /// `working` on the first probe, **404** on every probe after it: the
    /// session was there when the wait started and is gone afterwards (deleted,
    /// archived, or lost by the gateway). The 1 Hz poll is the only path that
    /// sees it — and a 404 is a verdict, not something to wait out.
    GoneAfterFirstProbe,
    /// `working` on the first probe, **503** on every probe after it: the
    /// gateway is unhappy but the session may be fine, so the wait keeps going
    /// and the timeout row says what it last saw.
    GatewayUnhappyAfterFirstProbe,
    /// `working` at the initial check and another non-terminal status from the
    /// poll on (`hibernating`: neither `idle` nor `waiting`, so it is recorded
    /// and the wait keeps going). This is what tells the poll's observation
    /// apart from the initial check's — both write the same sentence otherwise.
    PollSeesAnotherStatus,
}

impl Scenario {
    /// `waiting` on the status probe: the wait ends on it without a WS frame,
    /// and asks once for the snapshot that names the question.
    fn blocked_on_ask(self) -> bool {
        matches!(
            self,
            Scenario::WaitingStatus
                | Scenario::WaitingThenSnapshot
                | Scenario::WaitingThenSettledSnapshot
        )
    }

    /// Any scenario whose status probe answers `waiting` at some point: only
    /// those may send the backfill's bare subscribe.
    fn may_backfill(self) -> bool {
        self.blocked_on_ask() || matches!(self, Scenario::PollFindsWaiting)
    }

    /// The backfill's snapshot subscribe is answered with a `sync_session`
    /// (the other `waiting` scenario lets it hang, which is the degraded path).
    fn answers_the_backfill(self) -> bool {
        matches!(
            self,
            Scenario::WaitingThenSnapshot
                | Scenario::WaitingThenSettledSnapshot
                | Scenario::PollFindsWaiting
        )
    }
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
    /// Bare (`replay` / `kinds` absent) subscribes — the ask-detail backfill's
    /// one snapshot request. Only the `waiting` scenarios may ever send one.
    backfill_subscribes: AtomicUsize,
    /// Fired once the backfill's snapshot subscribe has been answered: the
    /// snapshot frame is only sent after that (the client is already reading
    /// for it).
    backfill_subscribed: Notify,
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
        // The session is blocked on an ask (`waiting`, not `idle`): nothing
        // closed a turn, so `last_turn_*` stays null here too.
        Scenario::PollFindsWaiting if call > 1 => ("waiting", OPEN_TURN.to_string()),
        // A status the wait does not know: neither `idle` nor `waiting`, so it
        // is recorded and the wait keeps going — from the *poll*, which is the
        // only place this value ever comes from.
        Scenario::PollSeesAnotherStatus if call > 1 => ("hibernating", OPEN_TURN.to_string()),
        scenario if scenario.blocked_on_ask() => ("waiting", OPEN_TURN.to_string()),
        _ => ("working", OPEN_TURN.to_string()),
    };
    format!(r#"{{"session_id":"{SESSION_ID}","status":"{status}"{last_turn}}}"#)
}

/// `/api/session/get` stub: the idle exits call it to pick a best-effort
/// `result` (the last assistant message with text).
fn session_get_payload(sid: &str) -> String {
    format!(
        r#"{{"session_id":"{sid}","name":null,"template_name":null,"workspace":null,"status":"idle","messages":[{{"role":"user","content":"go"}},{{"role":"assistant","content":"the last closed turn"}}],"agent":null}}"#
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
        // 只有回填的裸订阅会把它置真（下面两处要据此通知 / 发快照）。
        let mut backfill_subscribe = false;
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
                // `wing wait` reads exactly two things off the socket — `turn_result` + `ask` — and nothing else: no
                // `sync_session` snapshot, no token increments. Keys literal: Python half is `TestSessionSubscribe`
                // in `libs/core/tests/test_gateway_http.py`. Only other allowed shape: ask-detail backfill.
                if gateway.scenario.may_backfill() && request.get("kinds").is_none() {
                    backfill_subscribe = true;
                    gateway.backfill_subscribes.fetch_add(1, Ordering::Relaxed);
                    ("200 OK", "{}".to_string())
                } else {
                    assert_eq!(request["replay"], false, "wait must not replay: {request}");
                    assert_eq!(
                        request["kinds"],
                        serde_json::json!(["turn_result", "ask"]),
                        "wait must narrow the live stream to turn_result + ask: {request}"
                    );
                    ("200 OK", "{}".to_string())
                }
            }
            "/api/session/status" => {
                assert!(
                    gateway.subscription_answered.load(Ordering::Relaxed),
                    "the status probe arrived before the subscription response"
                );
                assert_session_id_query(&head);
                let calls = gateway.status_calls.fetch_add(1, Ordering::Relaxed) + 1;
                match gateway.scenario {
                    // What a gateway that predates the endpoint answers, on
                    // every probe: the initial check is what reports it.
                    Scenario::StatusNotFound => (
                        "404 Not Found",
                        r#"{"detail":"session not found"}"#.to_string(),
                    ),
                    // The session was there at the initial check and is gone
                    // from the next probe on: the 1 Hz poll is where a wait
                    // learns it.
                    Scenario::GoneAfterFirstProbe if calls > 1 => (
                        "404 Not Found",
                        r#"{"detail":"session not found"}"#.to_string(),
                    ),
                    // A gateway that answers 5xx after the first probe: the
                    // session may still be fine, so the wait keeps polling and
                    // the timeout row says what it last saw.
                    Scenario::GatewayUnhappyAfterFirstProbe if calls > 1 => (
                        "503 Service Unavailable",
                        r#"{"error":"unavailable","detail":"gateway busy"}"#.to_string(),
                    ),
                    _ => {
                        if matches!(gateway.scenario, Scenario::SlowStatus) && calls > 1 {
                            // One hanging probe: `wing wait --timeout 2` used to sit
                            // here until the client's own 60 s request timeout.
                            tokio::time::sleep(SLOW_HTTP).await;
                        }
                        ("200 OK", session_status_payload(gateway.scenario, calls))
                    }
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
                    // The wait drops the probe at the deadline while history is still in flight.
                    tokio::time::sleep(SLOW_HTTP).await;
                }
                ("200 OK", session_get_payload(SESSION_ID))
            }
            _ => ("200 OK", "{}".to_string()),
        };
        if send_response(&mut stream, status, &payload).await.is_err() {
            return;
        }
        match path {
            // The backfill's subscribe releases its snapshot (when this
            // scenario has one to give); the wait's own subscribe is what
            // unblocks the status probe below.
            "/api/session/subscribe" if backfill_subscribe => {
                gateway.backfill_subscribed.notify_one()
            }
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
        Scenario::OversizedFrame => Some("x".repeat(FRAME_LIMIT + 1)),
        Scenario::TurnResult => Some(format!(
            r#"{{"type":"turn_result","subtype":"success","is_error":false,"result":"all good","num_turns":1,"duration_ms":12,"session_id":"{SESSION_ID}","created_at":"2026-01-01T00:00:00+00:00","request_id":"r"}}"#
        )),
        // The `ask` frame the subscription's `kinds` list lets through: the
        // live event a session blocked on a question sends instead of a turn
        // result.
        Scenario::AskWhileWorking => Some(ask_event_json("call_ask")),
        // No frame of its own: the HTTP status probe decides these. The
        // `waiting` ones may still get the backfill's snapshot below.
        Scenario::AlreadyIdleError
        | Scenario::AlreadyIdleSuccess
        | Scenario::PollToIdleError
        | Scenario::PollFindsIdle
        | Scenario::NeverFinishes
        | Scenario::StatusNotFound
        | Scenario::SlowStatus
        | Scenario::IdleThenSlowGet
        | Scenario::WaitingStatus
        | Scenario::WaitingThenSnapshot
        | Scenario::WaitingThenSettledSnapshot
        | Scenario::PollFindsWaiting
        | Scenario::GoneAfterFirstProbe
        | Scenario::GatewayUnhappyAfterFirstProbe
        | Scenario::PollSeesAnotherStatus => None,
    };
    if let Some(frame) = frame {
        let _ = ws.send(Message::Text(frame.into())).await;
    }
    // The rare path: the wait saw `waiting` on the status probe and asks once
    // for the snapshot that names the question. That snapshot is the only frame
    // this wait will ever get — the session has no turn outcome to send.
    if gateway.scenario.answers_the_backfill() {
        gateway.backfill_subscribed.notified().await;
        let events = match gateway.scenario {
            Scenario::WaitingThenSnapshot | Scenario::PollFindsWaiting => {
                format!("[{}]", ask_event_json("call_ask"))
            }
            // The probe said `waiting`, but by the time the snapshot answered
            // the ask was settled: nothing is open any more.
            _ => "[]".to_owned(),
        };
        let frame = format!(
            r#"{{"type":"sync_session","session_id":"{SESSION_ID}","status":"waiting","messages":[],"pending_user_messages":[],"events":{events},"created_at":"2026-01-01T00:00:00+00:00","request_id":"r"}}"#
        );
        let _ = ws.send(Message::Text(frame.into())).await;
    }
    wait_for_ws_disconnect(ws).await;
}

/// One `ask` fact event — the shape both the live frame and the snapshot's
/// `events` carry (the two halves of the same record).
fn ask_event_json(tool_call_id: &str) -> String {
    format!(
        r#"{{"type":"ask","tool_call_id":"{tool_call_id}","questions":[{{"id":"flavor","header":"Flavor","question":"Which flavor?","multiSelect":false,"options":[{{"label":"vanilla","description":""}}]}}],"session_id":"{SESSION_ID}","created_at":"2026-01-01T00:00:00+00:00","request_id":"r"}}"#
    )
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
        backfill_subscribes: AtomicUsize::new(0),
        backfill_subscribed: Notify::new(),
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

/// The other half of the same row: a session that is still there says so. A
/// timeout that saw `working` on its last probe names it — before this, "still
/// working" and "the probe got a 404" produced byte-for-byte the same row.
#[tokio::test]
async fn timeout_row_says_what_the_last_poll_saw() {
    let (home, _port, gateway) =
        start_gateway(Scenario::NeverFinishes, "wait-timeout-last-seen").await;

    let (code, stdout, stderr) =
        run_wing(&["wait", SESSION_ID, "--timeout", "2", "--json"], &home).await;
    let response = wait_output(&stdout, &stderr);
    assert_every_session_accounted_for(&response, &[SESSION_ID], &stdout);
    let result = &response["results"][0];
    assert_eq!(result["status"], "timeout", "{stdout}");
    assert_eq!(result["subtype"], "timeout", "{stdout}");
    assert_eq!(result["is_error"], true, "{stdout}");
    assert_eq!(code, 1, "stdout: {stdout}\nstderr: {stderr}");
    assert_eq!(
        result["result"], "timed out after 2s (last poll: status=working)",
        "the row has to say what the probe last saw: {stdout}"
    );
    // Note: the initial check answers `working` too, so this assertion alone
    // cannot tell the poll's write from the initial check's —
    // `timeout_row_reports_the_status_the_poll_saw` is the one that does.
    assert!(
        gateway.status_calls.load(Ordering::Relaxed) >= 2,
        "the wait has to have polled"
    );

    let _ = std::fs::remove_dir_all(&home);
}

/// A probe that **fails** is not a verdict (that is what 404 is for): a gateway
/// answering 5xx does not end the wait, but the timeout row says what it last
/// saw — the failure, verbatim.
#[tokio::test]
async fn timeout_row_reports_the_probe_failure_it_last_saw() {
    let (home, _port, gateway) = start_gateway(
        Scenario::GatewayUnhappyAfterFirstProbe,
        "wait-timeout-error",
    )
    .await;

    let (code, stdout, stderr) =
        run_wing(&["wait", SESSION_ID, "--timeout", "2", "--json"], &home).await;
    let response = wait_output(&stdout, &stderr);
    assert_every_session_accounted_for(&response, &[SESSION_ID], &stdout);
    let result = &response["results"][0];
    assert_eq!(
        result["status"], "timeout",
        "a 5xx is not a verdict — the wait runs on: {stdout}"
    );
    assert_eq!(result["subtype"], "timeout", "{stdout}");
    assert_eq!(result["is_error"], true, "{stdout}");
    assert_eq!(code, 1, "stdout: {stdout}\nstderr: {stderr}");
    let result_text = result["result"].as_str().unwrap_or_default();
    assert!(
        result_text.starts_with("timed out after 2s (last poll error: "),
        "the row has to say the probe failed: {result_text}"
    );
    assert!(
        result_text.contains("503"),
        "and carry the failure verbatim (status code included): {result_text}"
    );
    assert!(
        gateway.status_calls.load(Ordering::Relaxed) >= 2,
        "the 5xx has to have been polled"
    );

    let _ = std::fs::remove_dir_all(&home);
}

/// …and the observation has to be the **poll's**, not the initial check's: both
/// write the same sentence, so a scenario where only the poll sees `hibernating`
/// is what tells the two apart. (Deleting the poll's `Ok(st) => saw_status(…)`
/// leaves `timeout_row_says_what_the_last_poll_saw` green — the initial check
/// answers `working` there too — and turns this one red.)
#[tokio::test]
async fn timeout_row_reports_the_status_the_poll_saw() {
    let (home, _port, gateway) =
        start_gateway(Scenario::PollSeesAnotherStatus, "wait-timeout-poll-status").await;

    let (code, stdout, stderr) =
        run_wing(&["wait", SESSION_ID, "--timeout", "2", "--json"], &home).await;
    let response = wait_output(&stdout, &stderr);
    assert_every_session_accounted_for(&response, &[SESSION_ID], &stdout);
    let result = &response["results"][0];
    assert_eq!(result["status"], "timeout", "{stdout}");
    assert_eq!(result["is_error"], true, "{stdout}");
    assert_eq!(code, 1, "stdout: {stdout}\nstderr: {stderr}");
    assert_eq!(
        result["result"], "timed out after 2s (last poll: status=hibernating)",
        "the initial check saw `working`; only the poll can report this one: {stdout}"
    );
    assert!(
        gateway.status_calls.load(Ordering::Relaxed) >= 2,
        "the observation has to come off a poll, not the initial check"
    );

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

/// A 404 from the **poll** is a verdict, not a hiccup: the session was `working`
/// at the initial check and is gone one tick later. `--timeout 300` must not be
/// waited out — `status=gone` / `subtype=not_found` / exit 1, with
/// `common::session_error`'s sentence in `result` (the same wording
/// `wing info` / `wing interrupt` print).
///
/// Before this, the poll swallowed every probe failure (`let Ok(st) = … else {
/// continue }`), so a gone session and a working one produced the same row.
#[tokio::test]
async fn poll_finding_a_gone_session_ends_the_wait_instead_of_waiting_out_the_clock() {
    let (home, _port, gateway) = start_gateway(Scenario::GoneAfterFirstProbe, "wait-gone").await;

    let started = tokio::time::Instant::now();
    let (code, stdout, stderr) =
        run_wing(&["wait", SESSION_ID, "--timeout", "300", "--json"], &home).await;
    let elapsed = started.elapsed();

    let response = wait_output(&stdout, &stderr);
    assert_every_session_accounted_for(&response, &[SESSION_ID], &stdout);
    let result = &response["results"][0];
    assert_eq!(
        result["status"], "gone",
        "a session that is not there is its own ending: {stdout}"
    );
    assert_eq!(result["subtype"], "not_found", "{stdout}");
    assert_eq!(result["is_error"], true, "{stdout}");
    assert_eq!(
        code, 1,
        "a gone session is a failed wait\nstdout: {stdout}\nstderr: {stderr}"
    );
    assert!(
        result.get("last_turn_end").is_none(),
        "a gone session has no closed turn: {stdout}"
    );
    let result_text = result["result"].as_str().unwrap_or_default();
    assert!(
        result_text.contains(&format!("session {SESSION_ID} not found")),
        "the row names the session and what happened to it: {result_text}"
    );
    assert!(
        result_text.contains("wing ps --all"),
        "the row carries the way out (`wing ps --all`), not just the fact: {result_text}"
    );
    // The point: a 300 s budget is not spent on a session that is gone. What is
    // left is the best-effort unsubscribe sweep (CLEANUP_CAP, 0.5 s).
    assert!(
        elapsed <= Duration::from_secs(5),
        "`--timeout 300` must end on the 404, not on the clock: took {elapsed:?}"
    );
    // The initial probe saw `working` — the very first 1 Hz tick saw the 404.
    assert_eq!(
        gateway.status_calls.load(Ordering::Relaxed),
        2,
        "one poll round is enough to see the session is gone"
    );
    assert_light_probes_only(&gateway);

    let _ = std::fs::remove_dir_all(&home);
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
    // The path this test exists for: the second probe really was issued (and was still hanging when the deadline
    // dropped it). Without this the case would silently degrade into a plain "never answered" timeout whenever the
    // 1 Hz tick happened to miss the 2 s window.
    assert!(
        gateway.status_calls.load(Ordering::Relaxed) >= 2,
        "the slow probe has to have been in flight"
    );

    let _ = std::fs::remove_dir_all(&home);
}

/// When the history request hangs, the deadline drops the probe before
/// settlement. The pending session must still appear in the timeout results.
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

/// An already spent budget accounts for every session without a status probe.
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
    assert_eq!(
        gateway.status_calls.load(Ordering::Relaxed),
        0,
        "a spent budget must not start a probe"
    );
    assert!(
        elapsed <= Duration::from_secs(2),
        "a 0s budget must not wait, took {elapsed:?}"
    );

    let _ = std::fs::remove_dir_all(&home);
}

/// A session blocked on an Ask is `waiting`, not `idle`, and no amount of
/// waiting will make it idle: `wing wait --timeout 10` must stop on the status
/// probe (not sit out the whole budget), report `waiting` / `ask_pending` with
/// `is_error` / exit 1, and — since this gateway never answers the backfill's
/// snapshot subscribe — point at `wing asks <sid>` for the question.
#[tokio::test]
async fn waiting_session_ends_the_wait_on_the_status_probe() {
    let (home, _port, gateway) = start_gateway(Scenario::WaitingStatus, "wait-waiting").await;

    let started = tokio::time::Instant::now();
    let (code, stdout, stderr) =
        run_wing(&["wait", SESSION_ID, "--timeout", "10", "--json"], &home).await;
    let elapsed = started.elapsed();

    let response = wait_output(&stdout, &stderr);
    assert_every_session_accounted_for(&response, &[SESSION_ID], &stdout);
    let result = &response["results"][0];
    assert_eq!(result["session_id"], SESSION_ID, "{stdout}");
    assert_eq!(result["status"], "waiting", "{stdout}");
    assert_eq!(result["subtype"], "ask_pending", "{stdout}");
    assert_eq!(
        result["is_error"], true,
        "a session that cannot settle is still a failure: {stdout}"
    );
    assert_eq!(code, 1, "stdout: {stdout}\nstderr: {stderr}");
    assert!(
        result.get("pending_asks").is_none(),
        "no snapshot answered → no detail, and the key stays out of the JSON: {stdout}"
    );
    let result_text = result["result"].as_str().unwrap_or_default();
    assert!(
        result_text.contains("waiting on an Ask"),
        "the result must say what the session is blocked on: {result_text}"
    );
    assert!(
        result_text.contains(&format!("wing asks {SESSION_ID}")),
        "the detail-less result must name the command that has the question: {result_text}"
    );
    // The point of the whole thing: `--timeout 10` is not waited out. What is
    // left is the backfill's one shared snapshot budget (ASK_DETAIL_CAP, 1 s).
    assert!(
        elapsed <= Duration::from_secs(3),
        "`--timeout 10` on a waiting session must end in the backfill budget, took {elapsed:?}"
    );
    // The initial probe answered `waiting` — the wait never had to tick.
    assert_eq!(
        gateway.status_calls.load(Ordering::Relaxed),
        1,
        "the initial status probe is enough to see the session is blocked"
    );
    assert_light_probes_only(&gateway);
    assert_eq!(
        gateway.backfill_subscribes.load(Ordering::Relaxed),
        1,
        "the detail-less waiting result has to ask for its snapshot once"
    );
    assert_eq!(
        gateway.get_calls.load(Ordering::Relaxed),
        0,
        "a waiting session has no closed turn to read a result from"
    );

    let _ = std::fs::remove_dir_all(&home);
}

/// The live path: the session is `working` when the wait starts and then asks a
/// question on the socket. The `ask` frame (the second kind the subscription
/// lets through) ends the wait with the question and the `tool_call_id` to
/// answer it — no polling round, no snapshot round trip.
#[tokio::test]
async fn ask_event_ends_the_wait_with_the_question() {
    let (home, _port, gateway) = start_gateway(Scenario::AskWhileWorking, "wait-ask-event").await;

    let started = tokio::time::Instant::now();
    let (code, stdout, stderr) =
        run_wing(&["wait", SESSION_ID, "--timeout", "10", "--json"], &home).await;
    let elapsed = started.elapsed();

    let response = wait_output(&stdout, &stderr);
    assert_every_session_accounted_for(&response, &[SESSION_ID], &stdout);
    let result = &response["results"][0];
    assert_eq!(result["session_id"], SESSION_ID, "{stdout}");
    assert_eq!(result["status"], "waiting", "{stdout}");
    assert_eq!(result["subtype"], "ask_pending", "{stdout}");
    assert_eq!(result["is_error"], true, "{stdout}");
    assert_eq!(code, 1, "stdout: {stdout}\nstderr: {stderr}");
    assert_eq!(
        result["pending_asks"][0]["tool_call_id"], "call_ask",
        "the frame's tool_call_id is what unblocks the session: {stdout}"
    );
    assert_eq!(
        result["pending_asks"][0]["questions"][0]["question"], "Which flavor?",
        "the question travels with the result: {stdout}"
    );
    let result_text = result["result"].as_str().unwrap_or_default();
    assert!(
        result_text.contains("--tool-call-id call_ask"),
        "the result carries the command that unblocks it: {result_text}"
    );
    assert!(
        elapsed <= Duration::from_secs(3),
        "the ask ends the wait, not the 10s timeout: took {elapsed:?}"
    );
    // The detail came off the frame: the backfill had nothing left to do.
    assert_eq!(
        gateway.backfill_subscribes.load(Ordering::Relaxed),
        0,
        "an ask with detail must not ask for a snapshot"
    );

    let _ = std::fs::remove_dir_all(&home);
}

/// The rare path's **success** branch: the status probe says `waiting`, and the
/// backfill's one snapshot answers with the open ask — so the wait reports the
/// `tool_call_id` to answer even though no `ask` frame ever reached it. (Without
/// this scenario the whole snapshot → `collect_asks` → replace path had no
/// coverage at all.)
#[tokio::test]
async fn waiting_session_gets_its_ask_from_the_backfill_snapshot() {
    let (home, _port, gateway) =
        start_gateway(Scenario::WaitingThenSnapshot, "wait-waiting-snapshot").await;

    let started = tokio::time::Instant::now();
    let (code, stdout, stderr) =
        run_wing(&["wait", SESSION_ID, "--timeout", "10", "--json"], &home).await;
    let elapsed = started.elapsed();

    let response = wait_output(&stdout, &stderr);
    assert_every_session_accounted_for(&response, &[SESSION_ID], &stdout);
    let result = &response["results"][0];
    assert_eq!(result["status"], "waiting", "{stdout}");
    assert_eq!(result["subtype"], "ask_pending", "{stdout}");
    assert_eq!(result["is_error"], true, "{stdout}");
    assert_eq!(code, 1, "stdout: {stdout}\nstderr: {stderr}");
    assert_eq!(
        result["pending_asks"][0]["tool_call_id"], "call_ask",
        "the snapshot is where the id comes from on this path: {stdout}"
    );
    assert_eq!(
        result["pending_asks"][0]["questions"][0]["question"], "Which flavor?",
        "{stdout}"
    );
    let result_text = result["result"].as_str().unwrap_or_default();
    assert!(
        result_text.contains("--tool-call-id call_ask"),
        "the result carries the command that unblocks it: {result_text}"
    );
    assert!(
        !result_text.contains("wing asks"),
        "the detail came through — no need to point at `wing asks`: {result_text}"
    );
    assert!(
        elapsed <= Duration::from_secs(3),
        "one snapshot round trip, not the 10s timeout: took {elapsed:?}"
    );
    assert_eq!(
        gateway.backfill_subscribes.load(Ordering::Relaxed),
        1,
        "one shared snapshot request for the waiting result"
    );
    // The snapshot came with the ask, so the detail is complete — the wait
    // never had to run a poll round.
    assert_eq!(gateway.status_calls.load(Ordering::Relaxed), 1);

    let _ = std::fs::remove_dir_all(&home);
}

/// The race the snapshot can also answer: the probe saw `waiting`, but by the
/// time the snapshot came back there was no open ask (answered / cancelled /
/// expired in the gap). The verdict must not claim a pending question or send
/// the caller to `wing asks` for one that is gone — the move that makes
/// progress is waiting again.
#[tokio::test]
async fn waiting_session_whose_ask_was_settled_does_not_claim_a_question() {
    let (home, _port, gateway) =
        start_gateway(Scenario::WaitingThenSettledSnapshot, "wait-ask-settled").await;

    let started = tokio::time::Instant::now();
    let (code, stdout, stderr) =
        run_wing(&["wait", SESSION_ID, "--timeout", "10", "--json"], &home).await;
    let elapsed = started.elapsed();

    let response = wait_output(&stdout, &stderr);
    assert_every_session_accounted_for(&response, &[SESSION_ID], &stdout);
    let result = &response["results"][0];
    assert_eq!(result["status"], "waiting", "{stdout}");
    assert_eq!(
        result["subtype"], "ask_settled",
        "the ask is gone — `ask_pending` would be a lie: {stdout}"
    );
    assert_eq!(result["is_error"], true, "{stdout}");
    assert_eq!(code, 1, "stdout: {stdout}\nstderr: {stderr}");
    assert!(
        result.get("pending_asks").is_none(),
        "nothing is pending: {stdout}"
    );
    let result_text = result["result"].as_str().unwrap_or_default();
    assert!(
        !result_text.contains("wing asks"),
        "there is no question to go look at: {result_text}"
    );
    assert!(
        result_text.contains(&format!("wing wait {SESSION_ID}")),
        "the move that makes progress is waiting again: {result_text}"
    );
    assert!(
        elapsed <= Duration::from_secs(3),
        "one snapshot round trip, not the 10s timeout: took {elapsed:?}"
    );
    assert_eq!(gateway.backfill_subscribes.load(Ordering::Relaxed), 1);

    let _ = std::fs::remove_dir_all(&home);
}

/// The 1 Hz safety net's `waiting` branch: the session is `working` when the
/// wait starts and turns `waiting` afterwards, with no WS frame ever sent. The
/// poll sees it, stops the wait (instead of polling to `--timeout`), and the
/// backfill names the question off the snapshot.
#[tokio::test]
async fn the_poll_safety_net_stops_on_waiting_and_backfills_the_ask() {
    let (home, _port, gateway) =
        start_gateway(Scenario::PollFindsWaiting, "wait-poll-waiting").await;

    let started = tokio::time::Instant::now();
    let (code, stdout, stderr) =
        run_wing(&["wait", SESSION_ID, "--timeout", "10", "--json"], &home).await;
    let elapsed = started.elapsed();

    let response = wait_output(&stdout, &stderr);
    assert_every_session_accounted_for(&response, &[SESSION_ID], &stdout);
    let result = &response["results"][0];
    assert_eq!(result["status"], "waiting", "{stdout}");
    assert_eq!(result["subtype"], "ask_pending", "{stdout}");
    assert_eq!(result["is_error"], true, "{stdout}");
    assert_eq!(code, 1, "stdout: {stdout}\nstderr: {stderr}");
    assert_eq!(
        result["pending_asks"][0]["tool_call_id"], "call_ask",
        "the backfill names the ask the poll only saw as a status: {stdout}"
    );
    assert!(
        gateway.status_calls.load(Ordering::Relaxed) >= 2,
        "the 1 Hz probe has to be the path that saw the session turn waiting"
    );
    assert_eq!(
        gateway.backfill_subscribes.load(Ordering::Relaxed),
        1,
        "one snapshot request for the waiting result"
    );
    assert!(
        elapsed <= Duration::from_secs(3),
        "one tick plus one snapshot, not the 10s timeout: took {elapsed:?}"
    );

    let _ = std::fs::remove_dir_all(&home);
}

const OTHER_SESSION: &str = "20260101-000001-testtest";
const RACE_CAP: Duration = Duration::from_secs(3);
static RACE_SEQ: AtomicUsize = AtomicUsize::new(0);

struct ProbeRequest {
    path: String,
    sid: String,
    response: oneshot::Sender<String>,
}

impl ProbeRequest {
    fn release_if_quick(self, release: bool) -> Option<Self> {
        if release {
            self.status("working");
            None
        } else {
            Some(self)
        }
    }

    fn status(self, status: &str) {
        self.response
            .send(format!(
                r#"{{"session_id":"{}","status":"{status}"{OPEN_TURN}}}"#,
                self.sid
            ))
            .unwrap();
    }
}

struct RaceGateway {
    socket: mpsc::Sender<WebSocketStream<TcpStream>>,
    probes: mpsc::UnboundedSender<ProbeRequest>,
    subscribed: AtomicUsize,
    unsubscribed: Mutex<Vec<String>>,
}

async fn handle_race_conn(mut stream: TcpStream, gateway: Arc<RaceGateway>) {
    let mut buf = Vec::new();
    while let Some((head, body)) = read_request(&mut stream, &mut buf).await {
        let path = request_path(&head);
        let response = match path {
            "/ws" => {
                let mut ws = upgrade_websocket(stream, &head).await.unwrap();
                send_connected(&mut ws, "fake").await.unwrap();
                gateway.socket.send(ws).await.unwrap();
                return;
            }
            "/api/health" => {
                r#"{"service":"wing-gateway","status":"ok","version":"test","uptime":1}"#.to_owned()
            }
            "/api/session/subscribe" => {
                gateway.subscribed.fetch_add(1, Ordering::Relaxed);
                let request: serde_json::Value = serde_json::from_slice(&body).unwrap();
                assert_eq!(request["replay"], false, "unexpected replay: {request}");
                assert_eq!(request["kinds"], serde_json::json!(["turn_result", "ask"]));
                "{}".to_owned()
            }
            "/api/session/unsubscribe" => {
                let request: serde_json::Value = serde_json::from_slice(&body).unwrap();
                gateway
                    .unsubscribed
                    .lock()
                    .unwrap()
                    .push(request["session_id"].as_str().unwrap().to_owned());
                "{}".to_owned()
            }
            path => {
                // The test owns the reply while it drives the concurrently open socket.
                let (_, query) = request_target(&head).split_once('?').unwrap_or_default();
                let sid = url::form_urlencoded::parse(query.as_bytes())
                    .find(|(key, _)| key == "session_id")
                    .map(|(_, value)| value.into_owned())
                    .unwrap_or_default();
                let (response, reply) = oneshot::channel();
                gateway
                    .probes
                    .send(ProbeRequest {
                        path: path.to_owned(),
                        sid,
                        response,
                    })
                    .unwrap();
                let Ok(payload) = reply.await else { return };
                payload
            }
        };
        if send_response(&mut stream, "200 OK", &response)
            .await
            .is_err()
        {
            return;
        }
    }
}

struct ProbeRace {
    home: PathBuf,
    child: Option<tokio::process::Child>,
    gateway: Arc<RaceGateway>,
    ws: WebSocketStream<TcpStream>,
    probes: mpsc::UnboundedReceiver<ProbeRequest>,
}

impl ProbeRace {
    async fn start(sids: &[&str], timeout: &str, json: bool) -> Self {
        let (socket, mut sockets) = mpsc::channel(1);
        let (sender, probes) = mpsc::unbounded_channel();
        let gateway = Arc::new(RaceGateway {
            socket,
            probes: sender,
            subscribed: AtomicUsize::new(0),
            unsubscribed: Mutex::default(),
        });
        let tag = format!("wait-race-{}", RACE_SEQ.fetch_add(1, Ordering::Relaxed));
        let (home, _) =
            start_fake_gateway("wing-e2e", &tag, gateway.clone(), handle_race_conn).await;
        let mut args = vec!["wait"];
        args.extend_from_slice(sids);
        args.extend(["--timeout", timeout]);
        if json {
            args.push("--json");
        }
        let child = wing_command(&args, &home)
            .env_clear()
            .envs(std::env::var_os("LLVM_PROFILE_FILE").map(|path| ("LLVM_PROFILE_FILE", path)))
            .env("HOME", &home)
            .env("WING_HOME", &home)
            .env("WING_GATEWAY_CMD", home.join("disabled"))
            .current_dir(&home)
            .spawn()
            .unwrap();
        let ws = tokio::time::timeout(RACE_CAP, sockets.recv())
            .await
            .expect("wait did not connect to the fake gateway")
            .unwrap();
        Self {
            home,
            child: Some(child),
            gateway,
            ws,
            probes,
        }
    }

    async fn request(&mut self, path: &str) -> ProbeRequest {
        let request = tokio::time::timeout(RACE_CAP, self.probes.recv())
            .await
            .unwrap_or_else(|_| panic!("wait did not request {path}"))
            .unwrap();
        assert_eq!(request.path, path, "request for {}", request.sid);
        request
    }

    async fn status(&mut self, sid: &str) -> ProbeRequest {
        let request = self.request("/api/session/status").await;
        assert_eq!(request.sid, sid);
        request
    }

    async fn turn(&mut self, sid: &str, subtype: &str, content: &str) {
        let event = serde_json::json!({
            "type": "turn_result", "subtype": subtype, "is_error": subtype != "success",
            "result": content, "num_turns": 1, "duration_ms": 12, "session_id": sid,
            "created_at": "2026-01-01T00:00:00+00:00", "request_id": "r"
        });
        self.ws
            .send(Message::Text(event.to_string().into()))
            .await
            .unwrap();
    }

    async fn first_session_poll(&mut self) -> ProbeRequest {
        self.status(SESSION_ID).await.status("working");
        self.status(OTHER_SESSION).await.status("working");
        let first_poll = self.request("/api/session/status").await;
        if first_poll.sid == OTHER_SESSION {
            first_poll.status("working");
            self.status(SESSION_ID).await
        } else {
            assert_eq!(first_poll.sid, SESSION_ID);
            first_poll
        }
    }

    async fn history(&mut self, sid: &str) {
        let history = self.request("/api/session/get").await;
        assert_eq!(history.sid, sid);
        history.response.send(session_get_payload(sid)).unwrap();
    }

    async fn confirm_frames_read(&mut self) {
        let payload = b"wait-race".to_vec();
        self.ws
            .send(Message::Ping(payload.clone().into()))
            .await
            .unwrap();
        let pong = tokio::time::timeout(RACE_CAP, self.ws.next()).await;
        assert!(matches!(pong, Ok(Some(Ok(Message::Pong(data)))) if data == payload));
    }

    async fn close(&mut self) {
        self.ws
            .close(Some(CloseFrame {
                code: CloseCode::Normal,
                reason: "p22-end".into(),
            }))
            .await
            .unwrap();
    }

    async fn finish(mut self, sids: &[&str]) -> (i32, String, String) {
        let output = tokio::time::timeout(RACE_CAP, self.child.take().unwrap().wait_with_output())
            .await
            .expect("wait must exit within 3s of the signal with a probe still held")
            .unwrap();
        if let Ok(request) = self.probes.try_recv() {
            panic!("unexpected {} for {}", request.path, request.sid);
        }
        assert_eq!(self.gateway.subscribed.load(Ordering::Relaxed), sids.len());
        let mut expected = sids.to_vec();
        expected.sort_unstable();
        let mut actual = self.gateway.unsubscribed.lock().unwrap().clone();
        actual.sort_unstable();
        assert_eq!(actual, expected);
        (
            output.status.code().unwrap(),
            String::from_utf8(output.stdout).unwrap(),
            String::from_utf8(output.stderr).unwrap(),
        )
    }
}

impl Drop for ProbeRace {
    fn drop(&mut self) {
        drop(self.child.take());
        let _ = std::fs::remove_dir_all(&self.home);
    }
}

fn assert_live_success(output: (i32, String, String), content: &str) {
    let (code, stdout, stderr) = output;
    assert_eq!(code, 0, "stdout={stdout}, stderr={stderr}");
    let response = wait_output(&stdout, &stderr);
    let row = &response["results"][0];
    assert_eq!(row["status"], "idle");
    assert_eq!(row["subtype"], "success");
    assert_eq!(row["result"], content);
    assert_eq!(response["results"].as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn live_success_during_initial_status() {
    let mut race = ProbeRace::start(&[SESSION_ID], "2", true).await;
    let _held = race.status(SESSION_ID).await;
    race.turn(SESSION_ID, "success", "all good").await;
    assert_live_success(race.finish(&[SESSION_ID]).await, "all good");
}

#[tokio::test]
async fn live_success_during_polled_status() {
    for (timeout, quick) in [("2", false), ("10", false), ("2", true)] {
        let mut race = ProbeRace::start(&[SESSION_ID], timeout, true).await;
        race.status(SESSION_ID).await.status("working");
        let probe = race.status(SESSION_ID).await;
        race.turn(SESSION_ID, "success", "all good").await;
        let _held = probe.release_if_quick(quick);
        assert_live_success(race.finish(&[SESSION_ID]).await, "all good");
    }
}

#[tokio::test]
async fn live_success_during_polled_history() {
    let mut race = ProbeRace::start(&[SESSION_ID], "2", true).await;
    race.status(SESSION_ID).await.status("working");
    race.status(SESSION_ID).await.status("idle");
    let held = race.request("/api/session/get").await;
    assert_eq!(held.sid, SESSION_ID);
    race.turn(SESSION_ID, "success", "all good").await;
    assert_live_success(race.finish(&[SESSION_ID]).await, "all good");
}

#[tokio::test]
async fn live_ask_during_polled_status() {
    for (timeout, json, quick) in [
        ("2", true, false),
        ("10", true, false),
        ("10", false, false),
        ("2", true, true),
    ] {
        let mut race = ProbeRace::start(&[SESSION_ID], timeout, json).await;
        race.status(SESSION_ID).await.status("working");
        let probe = race.status(SESSION_ID).await;
        race.ws
            .send(Message::Text(ask_event_json("call_ask").into()))
            .await
            .unwrap();
        let _held = probe.release_if_quick(quick);
        let (code, stdout, stderr) = race.finish(&[SESSION_ID]).await;
        assert_eq!(code, 1, "stdout={stdout}, stderr={stderr}");
        if json {
            let response = wait_output(&stdout, &stderr);
            let row = &response["results"][0];
            assert_eq!(row["status"], "waiting", "{response}");
            assert_eq!(row["subtype"], "ask_pending");
            assert_eq!(row["pending_asks"][0]["tool_call_id"], "call_ask");
            assert_eq!(
                row["pending_asks"][0]["questions"][0]["question"],
                "Which flavor?"
            );
        } else {
            assert!(stdout.contains("call_ask"), "{stdout}");
            assert!(stdout.contains("Which flavor?"), "{stdout}");
        }
    }
}

#[tokio::test]
async fn live_close_during_polled_status() {
    for (timeout, json, quick) in [
        ("2", true, false),
        ("10", true, false),
        ("10", false, false),
        ("2", true, true),
    ] {
        let mut race = ProbeRace::start(&[SESSION_ID], timeout, json).await;
        race.status(SESSION_ID).await.status("working");
        let probe = race.status(SESSION_ID).await;
        race.close().await;
        let _held = probe.release_if_quick(quick);
        let (code, stdout, stderr) = race.finish(&[SESSION_ID]).await;
        assert_eq!(code, 1);
        assert!(stdout.is_empty(), "{stdout}");
        assert!(stderr.contains("p22-end"), "{stderr}");
        assert!(stderr.contains(SESSION_ID), "{stderr}");
    }
}

#[tokio::test]
async fn live_success_for_another_session_during_polled_status() {
    for quick in [false, true] {
        let mut race = ProbeRace::start(&[SESSION_ID, OTHER_SESSION], "2", true).await;
        let held = race.first_session_poll().await;
        race.turn(OTHER_SESSION, "success", "B complete").await;
        race.confirm_frames_read().await;
        let _held = held.release_if_quick(quick);
        let (code, stdout, stderr) = race.finish(&[SESSION_ID, OTHER_SESSION]).await;
        assert_eq!(code, 1);
        let response = wait_output(&stdout, &stderr);
        assert_every_session_accounted_for(&response, &[SESSION_ID, OTHER_SESSION], &stdout);
        assert_eq!(response["results"][0]["session_id"], SESSION_ID);
        assert_eq!(response["results"][0]["status"], "timeout");
        assert_eq!(response["results"][1]["session_id"], OTHER_SESSION);
        assert_eq!(response["results"][1]["status"], "idle", "{response}");
        assert_eq!(response["results"][1]["subtype"], "success");
        assert_eq!(response["results"][1]["result"], "B complete");
    }
}

#[tokio::test]
async fn live_duplicate_does_not_restart_another_sessions_probe() {
    let mut race = ProbeRace::start(&[SESSION_ID, OTHER_SESSION], "10", true).await;
    let held = race.first_session_poll().await;
    race.turn(OTHER_SESSION, "success", "B complete").await;
    race.turn(OTHER_SESSION, "error_during_execution", "duplicate B")
        .await;
    race.confirm_frames_read().await;
    held.status("idle");
    race.history(SESSION_ID).await;
    let (code, stdout, stderr) = race.finish(&[SESSION_ID, OTHER_SESSION]).await;
    assert_eq!(code, 0, "stdout={stdout}, stderr={stderr}");
    let response = wait_output(&stdout, &stderr);
    assert_every_session_accounted_for(&response, &[SESSION_ID, OTHER_SESSION], &stdout);
    assert_eq!(response["results"][0]["session_id"], SESSION_ID);
    assert_eq!(response["results"][0]["result"], "the last closed turn");
    assert_eq!(response["results"][1]["session_id"], OTHER_SESSION);
    assert_eq!(response["results"][1]["result"], "B complete");
}

#[tokio::test]
async fn live_current_session_result_unblocks_the_next_http_probe() {
    let sids = [SESSION_ID, SESSION_ID, OTHER_SESSION];
    let mut race = ProbeRace::start(&sids, "10", true).await;
    let _held = race.status(SESSION_ID).await;
    race.turn(SESSION_ID, "success", "A complete").await;
    race.status(OTHER_SESSION).await.status("idle");
    race.history(OTHER_SESSION).await;
    let (code, stdout, stderr) = race.finish(&sids).await;
    assert_eq!(code, 0, "stdout={stdout}, stderr={stderr}");
    let response = wait_output(&stdout, &stderr);
    assert_every_session_accounted_for(&response, &sids, &stdout);
    let rows = response["results"].as_array().unwrap();
    assert_eq!(rows[0]["session_id"], SESSION_ID);
    assert_eq!(rows[0]["result"], "A complete");
    assert_eq!(rows[1], rows[0]);
    assert_eq!(rows[2]["session_id"], OTHER_SESSION);
    assert_eq!(rows[2]["result"], "the last closed turn");
}

#[tokio::test]
async fn live_turn_failure_survives_a_close_after_settlement() {
    let mut race = ProbeRace::start(&[SESSION_ID], "10", true).await;
    race.status(SESSION_ID).await.status("working");
    let _held = race.status(SESSION_ID).await;
    race.turn(SESSION_ID, "error_during_execution", "turn failed")
        .await;
    race.close().await;
    let (code, stdout, stderr) = race.finish(&[SESSION_ID]).await;
    assert_eq!(code, 1);
    assert!(stderr.is_empty(), "{stderr}");
    let response = wait_output(&stdout, &stderr);
    assert_every_session_accounted_for(&response, &[SESSION_ID], &stdout);
    let row = &response["results"][0];
    assert_eq!(row["status"], "idle");
    assert_eq!(row["subtype"], "error_during_execution");
    assert_eq!(row["result"], "turn failed");
    assert_eq!(row["is_error"], true);
}

#[tokio::test]
async fn history_timeout_keeps_a_session_already_settled_by_http() {
    let sids = [SESSION_ID, OTHER_SESSION];
    let mut race = ProbeRace::start(&sids, "2", true).await;
    race.status(SESSION_ID).await.status("idle");
    race.history(SESSION_ID).await;
    race.status(OTHER_SESSION).await.status("idle");
    let held = race.request("/api/session/get").await;
    assert_eq!(held.sid, OTHER_SESSION);
    let (code, stdout, stderr) = race.finish(&sids).await;
    assert_eq!(code, 1);
    let response = wait_output(&stdout, &stderr);
    assert_every_session_accounted_for(&response, &sids, &stdout);
    let rows = response["results"].as_array().unwrap();
    assert_eq!(rows[0]["session_id"], SESSION_ID);
    assert_eq!(rows[0]["subtype"], "success");
    assert_eq!(rows[0]["result"], "the last closed turn");
    assert_eq!(rows[1]["session_id"], OTHER_SESSION);
    assert_eq!(rows[1]["subtype"], "timeout");
}
