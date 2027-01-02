//! First stdin prompt with a real CLI and an isolated HTTP/WebSocket gateway.

use std::future::Future;
use std::path::PathBuf;
use std::process::{Output, Stdio};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;
use tokio::process::{Child, ChildStderr, ChildStdin, ChildStdout};
use tokio::sync::{Notify, mpsc, oneshot};
use tokio::time::timeout;
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::protocol::{CloseFrame, frame::coding::CloseCode};

#[allow(dead_code)]
#[path = "common/e2e.rs"]
mod e2e;

use e2e::{
    ScriptedEvents, is_websocket_upgrade, read_request, request_path, send_connected,
    send_json_with_status, start_fake_gateway, upgrade_websocket, wait_for_ws_disconnect,
    wing_command,
};

const SESSION: &str = "20260101-000000-beforeprompt";
const FORMATS: [&str; 3] = ["text", "json", "stream-json"];
const CLOSE_EXIT: Duration = Duration::from_secs(2);
const STEP_TIMEOUT: Duration = Duration::from_secs(10);
const HELD_SEND_ERROR: &str = "synthetic HTTP send failure after WebSocket shutdown";
const UNSENT: &str = "first user message was not sent";
const USER: &[u8] = b"{\"type\":\"user\",\"message\":{\"role\":\"user\",\"content\":\"A\"}}\n";

#[derive(Clone, Copy, Debug)]
enum Disconnect {
    CloseFrame,
    Tcp,
}

enum WsAction {
    Disconnect(Disconnect),
    Event(Value),
}

struct Gateway {
    subscription: Mutex<Option<Value>>,
    sends: Mutex<Vec<Value>>,
    subscribed: Notify,
    send_acknowledged: Notify,
    held_send_received: Notify,
    hold_send: Mutex<Option<oneshot::Receiver<()>>>,
    update_started: Notify,
    release_update: Notify,
    disconnected: Notify,
    actions: Mutex<Option<mpsc::UnboundedReceiver<WsAction>>>,
}

async fn handle_conn(mut stream: TcpStream, gateway: Arc<Gateway>) {
    let mut buf = Vec::new();
    while let Some((head, body)) = read_request(&mut stream, &mut buf).await {
        if request_path(&head) == "/ws" && is_websocket_upgrade(&head) {
            let mut ws = upgrade_websocket(stream, &head).await.unwrap();
            if send_connected(&mut ws, "before-prompt").await.is_ok() {
                let actions = gateway.actions.lock().unwrap().take().unwrap();
                drive_ws(ws, &gateway, actions).await;
            }
            return;
        }
        let mut status = "200 OK";
        let (payload, signal) = match request_path(&head) {
            "/api/health" => (
                json!({"service":"wing-gateway", "status":"ok", "version":"test", "uptime":1}),
                None,
            ),
            "/api/settings/status" => (
                json!({"valid":true, "setup_mode":false, "problems":[], "fingerprint":"test"}),
                None,
            ),
            "/api/session/create" => (
                json!({"session_id":SESSION, "template_name":"default", "workspace":null, "backend":"memory"}),
                None,
            ),
            "/api/session/subscribe" => {
                let request: Value = serde_json::from_slice(&body).unwrap();
                assert_eq!(request["session_id"], SESSION);
                assert_eq!(request["replay"], false);
                assert!(
                    gateway
                        .subscription
                        .lock()
                        .unwrap()
                        .replace(request)
                        .is_none()
                );
                (json!({"ok":true}), Some(&gateway.subscribed))
            }
            "/api/session/send" => {
                gateway
                    .sends
                    .lock()
                    .unwrap()
                    .push(serde_json::from_slice(&body).unwrap());
                let hold = gateway.hold_send.lock().unwrap().take();
                if let Some(release) = hold {
                    gateway.held_send_received.notify_one();
                    release.await.unwrap();
                    status = "502 Bad Gateway";
                    (json!({"detail":HELD_SEND_ERROR}), None)
                } else {
                    (
                        json!({"ok":true, "request_id":"fake"}),
                        Some(&gateway.send_acknowledged),
                    )
                }
            }
            "/api/session/update" => {
                let request: Value = serde_json::from_slice(&body).unwrap();
                assert_eq!(request["model_id"], "fake-model");
                assert_eq!(request["session_id"], SESSION);
                gateway.update_started.notify_one();
                gateway.release_update.notified().await;
                (json!({"ok":true}), None)
            }
            _ => {
                let _ = send_json_with_status(&mut stream, "404 Not Found", "{}").await;
                continue;
            }
        };
        if send_json_with_status(&mut stream, status, &payload.to_string())
            .await
            .is_err()
        {
            return;
        }
        if let Some(signal) = signal {
            signal.notify_one();
        }
    }
}

async fn drive_ws(
    mut ws: WebSocketStream<TcpStream>,
    gateway: &Gateway,
    mut actions: mpsc::UnboundedReceiver<WsAction>,
) {
    loop {
        tokio::select! {
            action = actions.recv() => match action {
                Some(WsAction::Disconnect(how)) => {
                    match how {
                        Disconnect::CloseFrame => {
                            ws.send(Message::Close(Some(CloseFrame {
                                code: CloseCode::Restart,
                                reason: "test-restart".into(),
                            }))).await.unwrap();
                            wait_for_ws_disconnect(ws).await;
                        }
                        Disconnect::Tcp => drop(ws),
                    }
                    gateway.disconnected.notify_one();
                    return;
                }
                Some(WsAction::Event(event)) => {
                    let subscription = gateway.subscription.lock().unwrap().clone();
                    let mut output = ScriptedEvents { ws: &mut ws, subscription: subscription.as_ref() };
                    if output.send(event).await.is_err() {
                        return;
                    }
                }
                None => return,
            },
            msg = ws.next() => {
                if !matches!(msg, Some(Ok(_))) {
                    return;
                }
            }
        }
    }
}

struct TestHome(PathBuf);

impl Drop for TestHome {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct Fixture {
    child: Child,
    stdin: Option<ChildStdin>,
    stdout: BufReader<ChildStdout>,
    stderr: ChildStderr,
    prefix: String,
    gateway: Arc<Gateway>,
    actions: mpsc::UnboundedSender<WsAction>,
    _home: TestHome,
}

async fn within<F: Future>(label: &str, future: F) -> F::Output {
    timeout(STEP_TIMEOUT, future)
        .await
        .unwrap_or_else(|_| panic!("timed out waiting for {label}"))
}

impl Fixture {
    async fn start(format: &str, case: &str) -> Self {
        let (actions, rx) = mpsc::unbounded_channel();
        let gateway = Arc::new(Gateway {
            subscription: Mutex::new(None),
            sends: Mutex::new(Vec::new()),
            subscribed: Notify::new(),
            send_acknowledged: Notify::new(),
            held_send_received: Notify::new(),
            hold_send: Mutex::new(None),
            update_started: Notify::new(),
            release_update: Notify::new(),
            disconnected: Notify::new(),
            actions: Mutex::new(Some(rx)),
        });
        let (home, _) = start_fake_gateway(
            "wing-before-prompt",
            &format!("{case}-{format}"),
            Arc::clone(&gateway),
            handle_conn,
        )
        .await;
        let home = TestHome(home);
        let mut command = wing_command(
            &["--input-format", "stream-json", "--output-format", format],
            &home.0,
        );
        command
            .env_clear()
            .env("WING_HOME", &home.0)
            .env("HOME", &home.0)
            .env("USERPROFILE", &home.0)
            .env("TMPDIR", &home.0)
            .current_dir(&home.0)
            .stdin(Stdio::piped());
        if let Some(profile) = std::env::var_os("LLVM_PROFILE_FILE") {
            command.env("LLVM_PROFILE_FILE", profile);
        }
        let mut child = command.spawn().unwrap();
        let mut test = Self {
            stdin: Some(child.stdin.take().unwrap()),
            stdout: BufReader::new(child.stdout.take().unwrap()),
            stderr: child.stderr.take().unwrap(),
            child,
            prefix: String::new(),
            gateway,
            actions,
            _home: home,
        };
        within("subscription response", test.gateway.subscribed.notified()).await;
        if format == "stream-json" {
            test.write(b"{\"type\":\"control_request\",\"request_id\":\"init\",\"request\":{\"subtype\":\"initialize\"}}\n").await;
            assert_control(&test.frame().await, "init");
        }
        test
    }

    async fn write(&mut self, bytes: &[u8]) {
        within("stdin write", self.stdin.as_mut().unwrap().write_all(bytes))
            .await
            .unwrap();
    }

    async fn frame(&mut self) -> Value {
        let mut line = String::new();
        let n = within("stdout frame", self.stdout.read_line(&mut line))
            .await
            .unwrap();
        assert!(n > 0, "stdout ended after {:?}", self.prefix);
        self.prefix.push_str(&line);
        serde_json::from_str(&line).unwrap()
    }

    fn disconnect(&self, how: Disconnect) {
        self.actions.send(WsAction::Disconnect(how)).unwrap();
    }

    fn event(&self, kind: &str, fields: Value) {
        let mut event = fields.as_object().unwrap().clone();
        event.insert("type".into(), json!(kind));
        event.insert("session_id".into(), json!(SESSION));
        event.insert("request_id".into(), json!("fake"));
        event.insert("created_at".into(), json!("2026-01-01T00:00:00+00:00"));
        self.actions
            .send(WsAction::Event(Value::Object(event)))
            .unwrap();
    }

    async fn output(&mut self) -> Output {
        let mut stdout = self.prefix.as_bytes().to_vec();
        let mut stderr = Vec::new();
        let (status, _, _) = tokio::try_join!(
            self.child.wait(),
            self.stdout.read_to_end(&mut stdout),
            self.stderr.read_to_end(&mut stderr),
        )
        .unwrap();
        Output {
            status,
            stdout,
            stderr,
        }
    }

    fn assert_sends(&self, expected: &[&str]) {
        let sends = self.gateway.sends.lock().unwrap();
        let actual: Vec<_> = sends
            .iter()
            .map(|body| {
                assert_eq!(body["session_id"], SESSION);
                body["content"].as_str().unwrap()
            })
            .collect();
        assert_eq!(actual, expected);
    }
}

fn assert_control(frame: &Value, id: &str) {
    assert_eq!(frame["type"], "control_response", "{frame}");
    assert_eq!(frame["response"]["subtype"], "success", "{frame}");
    assert_eq!(frame["response"]["request_id"], id, "{frame}");
}

fn frames(bytes: &[u8]) -> Vec<Value> {
    std::str::from_utf8(bytes)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

fn assert_only_controls(output: &Output, ids: &[&str]) {
    if ids.is_empty() {
        assert_eq!(output.stdout, b"");
    } else {
        let frames = frames(&output.stdout);
        assert_eq!(frames.len(), ids.len(), "{frames:?}");
        for (frame, id) in frames.iter().zip(ids) {
            assert_control(frame, id);
        }
    }
}

fn controls(format: &str) -> &[&str] {
    if format == "stream-json" {
        &["init"]
    } else {
        &[]
    }
}

fn failure_diagnostic(output: &Output) -> &str {
    let stderr = std::str::from_utf8(&output.stderr).unwrap();
    assert_eq!(output.status.code(), Some(1), "{stderr}");
    let mut lines = stderr.lines();
    assert_eq!(
        lines.next(),
        Some(format!("session_id: {SESSION}").as_str())
    );
    let diagnostic = lines.next().expect(stderr);
    assert!(diagnostic.starts_with("wing error: "), "{stderr}");
    assert_eq!(lines.next(), None, "{stderr}");
    diagnostic
}

fn assert_disconnect(output: &Output, how: Disconnect) {
    let diagnostic = failure_diagnostic(output);
    assert!(diagnostic.contains(UNSENT), "{diagnostic}");
    match how {
        Disconnect::CloseFrame => assert!(diagnostic.contains("code=1012"), "{diagnostic}"),
        Disconnect::Tcp => assert!(
            diagnostic.contains("read error:")
                || diagnostic.contains("gateway closed the connection"),
            "{diagnostic}"
        ),
    }
}

#[tokio::test]
async fn disconnect_exits_before_stdin_or_http_send() {
    for format in FORMATS {
        for how in [Disconnect::CloseFrame, Disconnect::Tcp] {
            let mut test = Fixture::start(format, &format!("{how:?}")).await;
            test.disconnect(how);
            let output = timeout(CLOSE_EXIT, test.output())
                .await
                .unwrap_or_else(|_| {
                    panic!("{format} {how:?}: CLI kept waiting for stdin after disconnect")
                });
            test.assert_sends(&[]);
            assert_disconnect(&output, how);
            assert_only_controls(&output, controls(format));
        }
    }
}

#[tokio::test]
async fn connection_stays_idle_and_then_accepts_the_first_message() {
    for format in FORMATS {
        let mut test = Fixture::start(format, "healthy").await;
        let idle = CLOSE_EXIT + Duration::from_millis(100);
        assert!(
            timeout(idle, test.child.wait()).await.is_err(),
            "{format} exited while idle"
        );
        test.write(USER).await;
        within(
            "send acknowledgement",
            test.gateway.send_acknowledged.notified(),
        )
        .await;
        test.event("turn_started", json!({}));
        test.event(
            "turn_result",
            json!({"uuid":"r-1", "subtype":"success", "is_error":false,
            "num_turns":1, "duration_ms":5, "result":"OK"}),
        );
        test.event("done", json!({}));
        if format == "stream-json" {
            assert_eq!(test.frame().await["result"], "OK");
        }
        drop(test.stdin.take());
        let output = within("healthy exit", test.output()).await;
        assert_eq!(output.status.code(), Some(0), "{output:?}");
        assert_eq!(
            std::str::from_utf8(&output.stderr).unwrap().trim_end(),
            format!("session_id: {SESSION}")
        );
        test.assert_sends(&["A"]);
        if format == "text" {
            assert_eq!(output.stdout, b"OK\n");
        } else {
            let frames = frames(&output.stdout);
            assert_eq!(frames.len(), controls(format).len() + 1, "{frames:?}");
            assert_eq!(frames.last().unwrap()["type"], "result");
            assert_eq!(frames.last().unwrap()["result"], "OK");
        }
    }
}

#[tokio::test]
async fn stdin_failure_keeps_its_own_diagnostic() {
    for format in FORMATS {
        for case in ["eof", "read-error"] {
            let mut test = Fixture::start(format, case).await;
            if case == "read-error" {
                test.write(b"\xff\n").await;
            } else {
                drop(test.stdin.take());
            }
            let output = within("stdin failure exit", test.output()).await;
            let diagnostic = failure_diagnostic(&output);
            assert!(diagnostic.contains("stdin"), "{diagnostic}");
            assert!(!diagnostic.contains(UNSENT), "{diagnostic}");
            test.assert_sends(&[]);
            assert_only_controls(&output, controls(format));
        }
    }
}

#[tokio::test]
async fn disconnect_preserves_an_in_flight_control_response() {
    let mut test = Fixture::start("stream-json", "control").await;
    test.write(b"{\"type\":\"control_request\",\"request_id\":\"model\",\"request\":{\"subtype\":\"set_model\",\"model\":\"fake-model\"}}\n").await;
    within(
        "model update request",
        test.gateway.update_started.notified(),
    )
    .await;
    test.disconnect(Disconnect::CloseFrame);
    within("WebSocket disconnect", test.gateway.disconnected.notified()).await;
    test.gateway.release_update.notify_one();
    let output = within("exit with control response", test.output()).await;
    test.assert_sends(&[]);
    assert_only_controls(&output, &["init", "model"]);
    assert_disconnect(&output, Disconnect::CloseFrame);
}

#[tokio::test]
async fn disconnect_after_http_send_does_not_claim_the_message_was_unsent() {
    for format in FORMATS {
        let mut test = Fixture::start(format, "after-send").await;
        test.write(USER).await;
        within(
            "send acknowledgement",
            test.gateway.send_acknowledged.notified(),
        )
        .await;
        if format == "stream-json" {
            test.event("turn_started", json!({}));
            test.event(
                "assistant_turn",
                json!({"uuid":"a-1", "model":"fake-model", "stop_reason":"end_turn",
                "content_blocks":[{"type":"text", "text":"pending"}]}),
            );
            assert_eq!(test.frame().await["type"], "assistant");
        }
        test.disconnect(Disconnect::CloseFrame);
        let output = within("post-send exit", test.output()).await;
        assert_eq!(output.status.code(), Some(1), "{output:?}");
        test.assert_sends(&["A"]);
        for stream in [&output.stdout, &output.stderr] {
            assert!(
                !std::str::from_utf8(stream).unwrap().contains(UNSENT),
                "{output:?}"
            );
        }
    }
}

#[tokio::test]
async fn disconnect_while_the_http_response_is_pending_preserves_the_send_error() {
    let mut test = Fixture::start("stream-json", "send-pending").await;
    let (release, hold) = oneshot::channel();
    *test.gateway.hold_send.lock().unwrap() = Some(hold);
    test.write(USER).await;
    within(
        "held send request",
        test.gateway.held_send_received.notified(),
    )
    .await;
    test.disconnect(Disconnect::CloseFrame);
    within("WebSocket disconnect", test.gateway.disconnected.notified()).await;
    release.send(()).unwrap();

    let output = within("exit after HTTP send failure", test.output()).await;
    let error = failure_diagnostic(&output);
    assert!(error.contains("Failed to send message"), "{error}");
    assert!(error.contains(HELD_SEND_ERROR), "{error}");
    assert!(!error.contains(UNSENT), "{error}");
    test.assert_sends(&["A"]);
    assert_only_controls(&output, &["init"]);
}
