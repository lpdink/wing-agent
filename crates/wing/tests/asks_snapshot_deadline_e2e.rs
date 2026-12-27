//! Exercise `wing asks` against a loopback gateway with scripted replay timing.

use std::process::Output;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use serde_json::Value;
use tokio::net::TcpStream;
use tokio::sync::Notify;
use tokio::time::{Instant, sleep_until, timeout};
use tokio_tungstenite::tungstenite::Message;

#[allow(dead_code)]
#[path = "common/e2e.rs"]
mod e2e;

use e2e::{
    RUN_TIMEOUT, WS_TEST_CLIENT_ID, header_value, read_request, request_path, send_connected,
    send_json, start_fake_gateway, upgrade_websocket, wait_for_ws_disconnect, wing_command,
};

const SESSION_ID: &str = "20260102-030405-a1b2c3d4";

struct Replay {
    schedule: Vec<(Duration, Value)>,
    requests: Mutex<Vec<String>>,
    subscribed_at: OnceLock<Instant>,
    subscribed: Notify,
    sent: AtomicUsize,
}

async fn handle_conn(mut stream: TcpStream, replay: Arc<Replay>) {
    let mut buf = Vec::new();
    while let Some((head, body)) = read_request(&mut stream, &mut buf).await {
        let path = request_path(&head);
        let method = head.split_whitespace().next().unwrap();
        replay
            .requests
            .lock()
            .unwrap()
            .push(format!("{method} {path}"));
        match (method, path) {
            ("GET", "/api/health") => {
                send_json(
                    &mut stream,
                    r#"{"service":"wing-gateway","status":"ok","version":"test","uptime":1}"#,
                )
                .await
                .unwrap();
            }
            ("GET", "/ws") => {
                let mut ws = upgrade_websocket(stream, &head).await.unwrap();
                send_connected(&mut ws, WS_TEST_CLIENT_ID).await.unwrap();
                replay.subscribed.notified().await;
                let subscribed_at = *replay.subscribed_at.get().unwrap();
                for (offset, event) in &replay.schedule {
                    tokio::select! {
                        _ = sleep_until(subscribed_at + *offset) => {}
                        _ = ws.next() => return,
                    }
                    if ws
                        .send(Message::Text(event.to_string().into()))
                        .await
                        .is_err()
                    {
                        return;
                    }
                    replay.sent.fetch_add(1, Ordering::Relaxed);
                }
                wait_for_ws_disconnect(ws).await;
                return;
            }
            ("POST", "/api/session/subscribe") => {
                let request: Value = serde_json::from_slice(&body).unwrap();
                assert_eq!(request["session_id"], SESSION_ID);
                assert_ne!(request["replay"], false);
                assert_eq!(header_value(&head, "x-client-id"), Some(WS_TEST_CLIENT_ID));
                send_json(&mut stream, r#"{"ok":true}"#).await.unwrap();
                replay.subscribed_at.set(Instant::now()).unwrap();
                replay.subscribed.notify_one();
            }
            _ => panic!("unexpected request: {method} {path}"),
        }
    }
}

fn fixture(kind: &str) -> Value {
    include_str!("fixtures/wire_events.jsonl")
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .find(|event| event["type"] == kind && event["session_id"] == SESSION_ID)
        .unwrap_or_else(|| panic!("missing {kind} fixture"))
}

async fn run_replay(
    tag: &str,
    schedule: Vec<(Duration, Value)>,
    flags: &[&str],
) -> (Output, Duration, usize) {
    let replay = Arc::new(Replay {
        schedule,
        requests: Mutex::new(Vec::new()),
        subscribed_at: OnceLock::new(),
        subscribed: Notify::new(),
        sent: AtomicUsize::new(0),
    });
    let (home, _) =
        start_fake_gateway("wing-asks-deadline", tag, replay.clone(), handle_conn).await;
    let mut args = vec!["asks", SESSION_ID, "--json"];
    args.extend_from_slice(flags);
    let mut command = wing_command(&args, &home);
    command
        .env_clear()
        .env("HOME", &home)
        .env("WING_HOME", &home)
        .current_dir(&home);
    // Keep coverage from the real CLI in the harness's profile directory.
    if let Some(profile) = std::env::var_os("LLVM_PROFILE_FILE") {
        command.env("LLVM_PROFILE_FILE", profile);
    }
    let child = command.spawn().unwrap();
    let output = timeout(RUN_TIMEOUT, child.wait_with_output()).await;
    let ended_at = Instant::now();
    let cleanup = std::fs::remove_dir_all(home);
    let output = output.expect("wing asks did not exit").unwrap();
    cleanup.unwrap();
    let elapsed = ended_at
        - *replay
            .subscribed_at
            .get()
            .expect("no successful subscription");
    assert_eq!(
        *replay.requests.lock().unwrap(),
        ["GET /api/health", "GET /ws", "POST /api/session/subscribe"]
    );
    (output, elapsed, replay.sent.load(Ordering::Relaxed))
}

#[tokio::test]
async fn asks_times_out_on_a_bad_snapshot_with_continuous_text_and_a_late_ask() {
    let mut bad_snapshot = fixture("sync_session");
    bad_snapshot
        .as_object_mut()
        .unwrap()
        .remove("pending_user_messages")
        .unwrap();
    let mut foreign_ask = fixture("ask");
    foreign_ask["session_id"] = Value::from("20260102-030405-00000000");
    let mut schedule = vec![
        (Duration::from_millis(50), bad_snapshot),
        (Duration::from_millis(100), foreign_ask),
    ];
    let text = fixture("text");
    schedule.extend([4, 8, 12, 14].map(|seconds| (Duration::from_secs(seconds), text.clone())));
    let sent_before_expiry = schedule.len();
    schedule.push((Duration::from_secs(17), fixture("ask")));

    let (output, elapsed, sent) = run_replay("timeout", schedule, &[]).await;
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert_eq!(output.status.code(), Some(1), "{elapsed:?}: {stderr}");
    assert!(output.stdout.is_empty(), "{:?}", output.stdout);
    assert_eq!(
        stderr,
        "wing asks error: received no session snapshot within 15s of subscribing\n"
    );
    assert!(
        (14.5..=16.5).contains(&elapsed.as_secs_f64()),
        "{elapsed:?}"
    );
    assert_eq!(sent, sent_before_expiry);
}

#[tokio::test]
async fn asks_wait_window_starts_after_the_snapshot() {
    let schedule = vec![
        (Duration::from_secs(12), fixture("sync_session")),
        (Duration::from_secs(16), fixture("ask")),
    ];
    let (output, elapsed, sent) = run_replay("independent-wait", schedule, &["--wait", "6"]).await;
    assert_eq!(
        output.status.code(),
        Some(0),
        "{elapsed:?}: {:?}",
        output.stderr
    );
    assert!(output.stderr.is_empty(), "{:?}", output.stderr);
    assert!(elapsed >= Duration::from_secs(16), "{elapsed:?}");
    assert_eq!(sent, 2);
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["session_id"], SESSION_ID);
    assert_eq!(report["status"], "waiting");
    assert_eq!(report["asks"][0]["tool_call_id"], "tc-contract-1");
}
