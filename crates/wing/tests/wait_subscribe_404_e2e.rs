//! Exercise batch subscription outcomes through the real `wing wait` binary.

use std::path::PathBuf;
use std::process::Output;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use futures_util::{SinkExt, StreamExt, stream::SplitSink};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::net::TcpStream;
use tokio::process::{Child, Command};
use tokio_tungstenite::{WebSocketStream, tungstenite::Message};

#[allow(dead_code)]
#[path = "common/e2e.rs"]
mod e2e;

use e2e::{
    assert_live_subscription, header_value, is_websocket_upgrade, read_request, request_path,
    request_target, send_json_with_status, start_fake_gateway, upgrade_websocket, wing_command,
};

const RUN_LIMIT: Duration = Duration::from_secs(5);
const TURN_END: &str = "2026-01-01T00:00:03.000001";
const CREATED_AT: &str = "2026-01-01T00:00:00+00:00";
const LIVE_TEXT: &str = "all good";
const IDLE_TEXT: &str = "the last closed turn";
const ASK_ID: &str = "call_ask";
const LONG_ARCHIVED_ID: &str = concat!(
    "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
    "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Route {
    Subscribe,
    Status,
    History,
    Backfill,
    Unsubscribe,
}

type WsWriter = SplitSink<WebSocketStream<TcpStream>, Message>;

#[derive(Default)]
struct Gateway {
    requests: Mutex<Vec<(Route, String)>>,
    ws: OnceLock<tokio::sync::Mutex<WsWriter>>,
}

impl Gateway {
    fn record(&self, route: Route, sid: &str) {
        self.requests.lock().unwrap().push((route, sid.into()));
    }

    fn ids(&self, route: Route) -> Vec<String> {
        self.requests
            .lock()
            .unwrap()
            .iter()
            .filter(|(actual, _)| *actual == route)
            .map(|(_, sid)| sid.clone())
            .collect()
    }

    async fn send(&self, message: Message) {
        self.ws
            .get()
            .unwrap()
            .lock()
            .await
            .send(message)
            .await
            .unwrap();
    }

    async fn event(&self, payload: Value) {
        self.send(Message::Text(payload.to_string().into())).await;
    }
}

fn turn(sid: &str, text: &str) -> Value {
    json!({
        "type": "turn_result", "subtype": "success", "is_error": false, "result": text,
        "num_turns": 1, "duration_ms": 12, "session_id": sid, "created_at": CREATED_AT,
        "request_id": "r",
    })
}

fn ask(sid: &str) -> Value {
    json!({
        "type": "ask", "tool_call_id": ASK_ID, "session_id": sid, "created_at": CREATED_AT,
        "request_id": "r", "questions": [{
            "id": "flavor", "header": "Flavor", "question": "Which flavor?", "multiSelect": false,
            "options": [{"label": "vanilla", "description": ""}],
        }],
    })
}

fn error(code: &str, detail: &str) -> Value {
    json!({"error": code, "detail": detail})
}

async fn subscribe(gateway: &Gateway, request: &Value) -> Option<(&'static str, Value)> {
    let sid = request["session_id"].as_str().unwrap();
    if request.get("kinds").is_none() {
        gateway.record(Route::Backfill, sid);
        assert_eq!(sid, "snapshot");
        assert!(request.get("replay").is_none());
        gateway
            .event(json!({
                "type": "sync_session", "session_id": sid, "status": "waiting", "messages": [],
                "pending_user_messages": [], "events": [ask(sid)], "created_at": CREATED_AT,
                "request_id": "r",
            }))
            .await;
        return Some(("200 OK", json!({})));
    }

    gateway.record(Route::Subscribe, sid);
    assert_live_subscription(std::slice::from_ref(request), sid, &["turn_result", "ask"]);
    let response = match sid {
        "missing" => ("404 Not Found", error("not_found", "session not found")),
        "archived" | LONG_ARCHIVED_ID => (
            "404 Not Found",
            error("session_archived", "session archived"),
        ),
        "long-detail" => ("404 Not Found", error("not_found", &"x".repeat(250))),
        "bare" => ("404 Not Found", json!({"detail": "bare 404"})),
        "unknown-code" => ("404 Not Found", error("other_error", "unrecognized code")),
        "bad-request" => (
            "400 Bad Request",
            error("not_found", "invalid subscription"),
        ),
        "busy" => (
            "503 Service Unavailable",
            error("unavailable", "gateway busy"),
        ),
        "transport" => return None,
        _ => {
            match sid {
                "live" | "Live" => gateway.event(turn(sid, LIVE_TEXT)).await,
                "question" => gateway.event(ask(sid)).await,
                _ => {}
            }
            ("200 OK", json!({}))
        }
    };
    Some(response)
}

async fn status(gateway: &Gateway, sid: &str) -> (&'static str, Value) {
    gateway.record(Route::Status, sid);
    let mut response = json!({"session_id": sid, "status": "working"});
    match sid {
        "idle" => {
            response["status"] = json!("idle");
            response["last_turn_subtype"] = json!("success");
            response["last_turn_end"] = json!(TURN_END);
        }
        "late" => return ("404 Not Found", error("not_found", "session not found")),
        "snapshot" => response["status"] = json!("waiting"),
        "late-frame" => {
            gateway.event(turn("missing", "stale completion")).await;
            gateway.event(ask("missing")).await;
            gateway.event(turn(sid, LIVE_TEXT)).await;
        }
        "disconnect" => gateway.send(Message::Close(None)).await,
        "live" | "Live" | "question" | "working" => {}
        _ => panic!("unexpected status probe for {sid}"),
    }
    ("200 OK", response)
}

async fn handle_conn(mut stream: TcpStream, gateway: Arc<Gateway>) {
    let mut buffer = Vec::new();
    while let Some((head, body)) = read_request(&mut stream, &mut buffer).await {
        let (code, response) = match request_path(&head) {
            "/ws" if is_websocket_upgrade(&head) => {
                let ws = upgrade_websocket(stream, &head).await.unwrap();
                let (writer, mut reader) = ws.split();
                assert!(gateway.ws.set(tokio::sync::Mutex::new(writer)).is_ok());
                gateway
                    .event(json!({"type": "connected", "client_id": "fake"}))
                    .await;
                while let Some(Ok(message)) = reader.next().await {
                    if message.is_close() {
                        break;
                    }
                }
                return;
            }
            "/api/health" => (
                "200 OK",
                json!({"service": "wing-gateway", "status": "ok", "version": "test", "uptime": 1}),
            ),
            "/api/session/subscribe" | "/api/session/unsubscribe" => {
                assert_eq!(header_value(&head, "x-client-id"), Some("fake"));
                let request: Value = serde_json::from_slice(&body).unwrap();
                if request_path(&head) == "/api/session/subscribe" {
                    let Some(response) = subscribe(&gateway, &request).await else {
                        return;
                    };
                    response
                } else {
                    gateway.record(Route::Unsubscribe, request["session_id"].as_str().unwrap());
                    ("200 OK", json!({}))
                }
            }
            "/api/session/status" | "/api/session/get" => {
                let (_, query) = request_target(&head).split_once('?').unwrap();
                let params: Vec<_> = url::form_urlencoded::parse(query.as_bytes()).collect();
                assert_eq!(params.len(), 1);
                let (key, sid) = &params[0];
                assert_eq!(key, "session_id");
                if request_path(&head) == "/api/session/status" {
                    status(&gateway, sid).await
                } else {
                    gateway.record(Route::History, sid);
                    assert_eq!(sid, "idle");
                    (
                        "200 OK",
                        json!({
                            "session_id": "idle", "status": "idle", "agent": null,
                            "messages": [{"role": "assistant", "content": IDLE_TEXT}],
                        }),
                    )
                }
            }
            path => panic!("unexpected request: {path}"),
        };
        if send_json_with_status(&mut stream, code, &response.to_string())
            .await
            .is_err()
        {
            return;
        }
    }
}

struct Fixture {
    home: PathBuf,
    gateway: Arc<Gateway>,
}

impl Fixture {
    async fn start() -> Self {
        static NEXT_ID: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let tag = NEXT_ID
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            .to_string();
        let gateway = Arc::<Gateway>::default();
        let (home, _) =
            start_fake_gateway("wait-subscribe-404", &tag, gateway.clone(), handle_conn).await;
        Self { home, gateway }
    }

    fn command(&self, ids: &[&str], timeout: &str, json: bool) -> Command {
        let mut args = vec!["wait"];
        args.extend_from_slice(ids);
        args.extend(["--timeout", timeout]);
        if json {
            args.push("--json");
        }
        let mut command = wing_command(&args, &self.home);
        command
            .env_clear()
            .env("HOME", &self.home)
            .env("WING_HOME", &self.home)
            .env("WING_GATEWAY_CMD", self.home.join("absent-gateway"))
            .current_dir(&self.home);
        if let Some(profile) = std::env::var_os("LLVM_PROFILE_FILE") {
            command.env("LLVM_PROFILE_FILE", profile);
        }
        command
    }

    async fn run(&self, ids: &[&str], timeout: &str, json: bool) -> (i32, String, String) {
        let mut command = self.command(ids, timeout, json);
        let output = collect(command.spawn().unwrap()).await;
        (
            output.status.code().unwrap(),
            String::from_utf8(output.stdout).unwrap(),
            String::from_utf8(output.stderr).unwrap(),
        )
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.home);
    }
}

async fn collect(child: Child) -> Output {
    tokio::time::timeout(RUN_LIMIT, child.wait_with_output())
        .await
        .expect("wing wait did not exit within 5 seconds")
        .unwrap()
}

fn results(stdout: &str, ids: &[&str]) -> Vec<Value> {
    let output: Value = serde_json::from_str(stdout).unwrap_or_else(|e| panic!("{e}: {stdout:?}"));
    let rows = output["results"].as_array().unwrap();
    let actual: Vec<_> = rows
        .iter()
        .map(|row| row["session_id"].as_str().unwrap())
        .collect();
    assert_eq!(actual, ids);
    rows.clone()
}

fn text_results<'a>(stdout: &'a str, ids: &[&str]) -> Vec<&'a str> {
    let rows: Vec<_> = stdout.trim_end().split("\n\n").collect();
    let actual: Vec<_> = rows
        .iter()
        .map(|row| {
            row.lines()
                .next()
                .unwrap()
                .strip_prefix("session_id:   ")
                .unwrap()
        })
        .collect();
    assert_eq!(actual, ids);
    rows
}

fn assert_local_error(sid: &str, row: &Value) {
    let (status, subtype) = if sid == "archived" {
        ("gone", "not_found")
    } else {
        ("unknown", "error")
    };
    assert_eq!(row["status"], status);
    assert_eq!(row["subtype"], subtype);
    assert_eq!(row["is_error"], true);
    assert_eq!(row["num_messages"], 0);
    assert!(row.get("last_turn_end").is_none());
    assert!(row.get("pending_asks").is_none());
    assert_local_error_text(sid, row["result"].as_str().unwrap());
}

fn assert_local_error_text(sid: &str, text: &str) {
    if sid == "archived" {
        assert!(text.contains("wing archive --restore archived"), "{text}");
    } else {
        for fragment in [
            "subscribe",
            "404",
            "session not found",
            "session ID and gateway endpoint",
        ] {
            assert!(text.contains(fragment), "{text}");
        }
        assert!(!text.contains("restore"), "{text}");
    }
}

fn assert_local_diagnostic(sid: &str, stderr: &str) {
    let lines: Vec<_> = stderr
        .lines()
        .filter(|line| line.contains("Failed to subscribe to"))
        .collect();
    assert_eq!(lines.len(), 1, "{stderr}");
    assert!(
        lines[0].contains(&format!("Failed to subscribe to {sid}:")),
        "{stderr}"
    );
    assert!(lines[0].contains("404"), "{stderr}");
}

fn assert_requests(
    gateway: &Gateway,
    subscribes: &[&str],
    probed: &[&str],
    history: &[&str],
    backfill: &[&str],
    removed: &[&str],
) {
    assert_eq!(gateway.ids(Route::Subscribe), subscribes);
    assert_eq!(gateway.ids(Route::Status), probed);
    assert_eq!(gateway.ids(Route::History), history);
    assert_eq!(gateway.ids(Route::Backfill), backfill);
    let mut actual = gateway.ids(Route::Unsubscribe);
    actual.sort_unstable();
    let mut expected = removed.to_vec();
    expected.sort_unstable();
    assert_eq!(actual, expected);
}

#[tokio::test]
async fn structured_404_preserves_all_batch_results_in_input_order() {
    let healthy = ["live", "idle", "question"];
    for json in [false, true] {
        let control = Fixture::start().await;
        let (code, expected, stderr) = control.run(&healthy, "2", json).await;
        assert_eq!(code, 1, "{stderr}");
        if json {
            let rows = results(&expected, &healthy);
            assert_eq!(rows[0]["result"], LIVE_TEXT);
            assert_eq!(rows[1]["result"], IDLE_TEXT);
            assert_eq!(rows[1]["last_turn_end"], TURN_END);
            assert_eq!(rows[2]["subtype"], "ask_pending");
            assert_eq!(rows[2]["pending_asks"][0]["tool_call_id"], ASK_ID);
        } else {
            let rows = text_results(&expected, &healthy);
            assert!(rows[0].contains(LIVE_TEXT));
            assert!(rows[1].contains(IDLE_TEXT) && rows[1].contains(TURN_END));
            assert!(rows[2].contains(&format!("tool_call_id:  {ASK_ID}")));
        }
        assert_requests(
            &control.gateway,
            &healthy,
            &healthy,
            &["idle"],
            &[],
            &healthy,
        );

        for failure in ["missing", "archived"] {
            for position in 0..=healthy.len() {
                let mut ids = healthy.to_vec();
                ids.insert(position, failure);
                let fixture = Fixture::start().await;
                let (code, stdout, stderr) = fixture.run(&ids, "2", json).await;
                assert_eq!(code, 1, "{ids:?}: {stderr}");
                assert_local_diagnostic(failure, &stderr);
                if json {
                    let mut rows = results(&stdout, &ids);
                    assert_local_error(failure, &rows.remove(position));
                    assert_eq!(rows, results(&expected, &healthy));
                } else {
                    let mut rows = text_results(&stdout, &ids);
                    assert_local_error_text(failure, rows.remove(position));
                    assert_eq!(rows, text_results(&expected, &healthy));
                }
                assert_requests(&fixture.gateway, &ids, &healthy, &["idle"], &[], &healthy);
            }
        }
    }
}

#[tokio::test]
async fn all_failed_and_repeated_ids_keep_every_original_position() {
    for json in [false, true] {
        for ids in [&["missing", "archived"][..], &["missing"], &["archived"]] {
            let fixture = Fixture::start().await;
            let (code, stdout, stderr) = fixture.run(ids, "300", json).await;
            assert_eq!(code, 1, "{stderr}");
            assert_eq!(stderr.matches("Failed to subscribe to").count(), ids.len());
            if json {
                for (sid, row) in ids.iter().zip(results(&stdout, ids)) {
                    assert_local_error(sid, &row);
                }
            } else {
                for (sid, row) in ids.iter().zip(text_results(&stdout, ids)) {
                    assert_local_error_text(sid, row);
                }
            }
            assert_requests(&fixture.gateway, ids, &[], &[], &[], &[]);
        }

        let fixture = Fixture::start().await;
        let ids = ["live", "missing", "live", "missing", "idle"];
        let unique = ["live", "missing", "idle"];
        let healthy = ["live", "idle"];
        let (code, stdout, stderr) = fixture.run(&ids, "2", json).await;
        assert_eq!(code, 1, "{stderr}");
        assert_local_diagnostic("missing", &stderr);
        if json {
            let rows = results(&stdout, &ids);
            assert_eq!(rows[0], rows[2]);
            assert_eq!(rows[1], rows[3]);
            assert_local_error("missing", &rows[1]);
        } else {
            let rows = text_results(&stdout, &ids);
            assert_eq!(rows[0], rows[2]);
            assert_eq!(rows[1], rows[3]);
            assert_local_error_text("missing", rows[1]);
        }
        assert_requests(
            &fixture.gateway,
            &unique,
            &healthy,
            &["idle"],
            &[],
            &healthy,
        );
    }

    let fixture = Fixture::start().await;
    let ids = ["live", "missing", "Live"];
    let (code, stdout, stderr) = fixture.run(&ids, "2", true).await;
    assert_eq!(code, 1, "{stderr}");
    let rows = results(&stdout, &ids);
    assert_eq!(rows[0]["result"], LIVE_TEXT);
    assert_eq!(rows[2]["result"], LIVE_TEXT);
    assert_requests(
        &fixture.gateway,
        &ids,
        &["live", "Live"],
        &[],
        &[],
        &["live", "Live"],
    );
}

#[tokio::test]
async fn only_successful_subscriptions_accept_late_frames_and_ask_backfill() {
    let fixture = Fixture::start().await;
    let ids = ["missing", "late-frame", "snapshot"];
    let healthy = ["late-frame", "snapshot"];
    let (code, stdout, stderr) = fixture.run(&ids, "2", true).await;
    assert_eq!(code, 1, "{stderr}");
    let rows = results(&stdout, &ids);
    assert_local_error("missing", &rows[0]);
    assert_eq!(rows[1]["result"], LIVE_TEXT);
    assert_eq!(rows[2]["subtype"], "ask_pending");
    assert_eq!(rows[2]["pending_asks"][0]["tool_call_id"], ASK_ID);
    assert_requests(
        &fixture.gateway,
        &ids,
        &healthy,
        &[],
        &["snapshot"],
        &healthy,
    );
}

#[tokio::test]
async fn local_failure_is_visible_before_working_session_settles() {
    let fixture = Fixture::start().await;
    let ids = ["working", "missing"];
    let mut child = fixture.command(&ids, "300", true).spawn().unwrap();
    let mut stderr = BufReader::new(child.stderr.take().unwrap());
    let mut line = String::new();
    let read = tokio::time::timeout(RUN_LIMIT, stderr.read_line(&mut line))
        .await
        .expect("subscription error did not surface before the other result")
        .unwrap();
    assert!(read > 0);
    assert_local_diagnostic("missing", &line);
    fixture.gateway.event(turn("working", LIVE_TEXT)).await;
    let output = collect(child).await;
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(results(&stdout, &ids)[0]["result"], LIVE_TEXT);
}

#[tokio::test]
async fn working_session_still_uses_the_wait_budget() {
    let fixture = Fixture::start().await;
    let ids = ["missing", "working"];
    let start = std::time::Instant::now();
    let (code, stdout, stderr) = fixture.run(&ids, "1", true).await;
    assert!(start.elapsed() >= Duration::from_millis(900));
    assert_eq!(code, 1, "{stderr}");
    let rows = results(&stdout, &ids);
    assert_local_error("missing", &rows[0]);
    assert_eq!(rows[1]["status"], "timeout");
    assert_eq!(
        rows[1]["result"],
        "timed out after 1s (last poll: status=working)"
    );
    assert_eq!(fixture.gateway.ids(Route::Status), ["working"]);
    assert_eq!(fixture.gateway.ids(Route::Unsubscribe), ["working"]);
}

#[tokio::test]
async fn text_keeps_subscription_recovery_hints_visible() {
    let fixture = Fixture::start().await;
    let ids = [LONG_ARCHIVED_ID, "long-detail"];
    let (code, stdout, stderr) = fixture.run(&ids, "300", false).await;
    assert_eq!(code, 1, "{stderr}");
    let rows = text_results(&stdout, &ids);
    assert!(
        rows[0].contains(&format!("`wing archive --restore {LONG_ARCHIVED_ID}`")),
        "{}",
        rows[0]
    );
    assert!(
        rows[1].contains("check the session ID and gateway endpoint"),
        "{}",
        rows[1]
    );
    assert_requests(&fixture.gateway, &ids, &[], &[], &[], &[]);
}

#[tokio::test]
async fn successful_wait_and_initial_status_404_keep_their_existing_outcomes() {
    for json in [false, true] {
        let fixture = Fixture::start().await;
        let ids = ["live", "idle"];
        let (code, stdout, stderr) = fixture.run(&ids, "2", json).await;
        assert_eq!(code, 0, "{stderr}");
        assert!(
            stdout.contains(LIVE_TEXT) && stdout.contains(IDLE_TEXT),
            "{stdout}"
        );
        assert_requests(&fixture.gateway, &ids, &ids, &["idle"], &[], &ids);

        let fixture = Fixture::start().await;
        let ids = ["live", "late", "idle", "question"];
        let (code, stdout, stderr) = fixture.run(&ids, "2", json).await;
        assert_eq!(code, 1, "{stderr}");
        if json {
            let rows = results(&stdout, &ids);
            assert_eq!(rows[1]["status"], "unknown");
            assert_eq!(rows[1]["subtype"], "error");
            assert_eq!(rows[3]["pending_asks"][0]["tool_call_id"], ASK_ID);
        } else {
            let rows = text_results(&stdout, &ids);
            assert!(
                rows[1].contains("unknown") && rows[1].contains("failed to get session status")
            );
            assert!(rows[3].contains(ASK_ID));
        }
        assert!(!stderr.contains("Failed to subscribe"), "{stderr}");
        assert_requests(&fixture.gateway, &ids, &ids, &["idle"], &[], &ids);
    }
}

#[tokio::test]
async fn global_failures_still_abort_without_partial_stdout() {
    for json in [false, true] {
        for (id, reason) in [
            ("bare", "API error (404):"),
            ("unknown-code", "unrecognized code"),
            ("bad-request", "API error (400):"),
            ("busy", "API error (503):"),
            ("transport", "HTTP request failed"),
        ] {
            let fixture = Fixture::start().await;
            let (code, stdout, stderr) = fixture
                .run(&["live", id, "idle", "question"], "300", json)
                .await;
            assert_eq!(code, 1, "{stderr}");
            assert!(stdout.is_empty(), "{stdout}");
            assert!(
                stderr.contains("wing wait error:") && stderr.contains(reason),
                "{stderr}"
            );
            assert_requests(&fixture.gateway, &["live", id], &[], &[], &[], &[]);
        }

        let fixture = Fixture::start().await;
        let (code, stdout, stderr) = fixture
            .run(&["live", "missing", "busy", "idle"], "300", json)
            .await;
        assert_eq!(code, 1);
        assert!(stdout.is_empty(), "{stdout}");
        assert_local_diagnostic_before_global(&stderr, "API error (503):");
        assert_requests(
            &fixture.gateway,
            &["live", "missing", "busy"],
            &[],
            &[],
            &[],
            &[],
        );

        let fixture = Fixture::start().await;
        let ids = ["missing", "disconnect"];
        let (code, stdout, stderr) = fixture.run(&ids, "300", json).await;
        assert_eq!(code, 1);
        assert!(stdout.is_empty(), "{stdout}");
        assert_local_diagnostic_before_global(&stderr, "gateway event stream closed");
        assert_requests(
            &fixture.gateway,
            &ids,
            &["disconnect"],
            &[],
            &[],
            &["disconnect"],
        );
    }
}

fn assert_local_diagnostic_before_global(stderr: &str, reason: &str) {
    let local = stderr
        .find("Failed to subscribe to missing: API error (404)")
        .unwrap();
    let global = stderr.find("wing wait error:").unwrap();
    assert!(
        local < global && stderr[global..].contains(reason),
        "{stderr}"
    );
}
