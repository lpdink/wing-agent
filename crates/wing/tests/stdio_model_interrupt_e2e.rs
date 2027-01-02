//! Real resident stdio process against a gated, loopback-only gateway.
//!
//! The fixture owns the split response body and update/interrupt gates. It uses the common
//! process launcher and HTTP/WS helpers, with a cancel-safe stdout reader for gated assertions.

use std::path::PathBuf;
use std::process::{ExitStatus, Stdio};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::StreamExt;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines};
use tokio::net::TcpStream;
use tokio::process::{Child, ChildStdin, ChildStdout};
use tokio::sync::{mpsc, oneshot};
use tokio::time::{Instant, timeout};

mod common;

use common::e2e::{
    ScriptedEvents, read_request, request_path, send_connected, send_json, send_json_with_status,
    start_fake_gateway, upgrade_websocket, wing_command,
};

const SESSION: &str = "20260101-000000-model-interrupt";
const MODEL: &str = "mock-b";
const HTTP_OK: &str = r#"{"ok":true}"#;
const GATE: Duration = Duration::from_secs(4);
const STARTUP: Duration = Duration::from_secs(30);
const KEEP_ALIVE: &str = r#"{"type":"keep_alive"}"#;

#[derive(Clone, Copy)]
enum UpdateReply {
    Success,
    Split,
    BadModel,
}

#[derive(Debug)]
enum Request {
    Send(String),
    Update(oneshot::Sender<()>),
    Interrupt,
}

enum Turn {
    Start,
    Interrupted,
    Finish(oneshot::Sender<bool>),
}

struct Gateway {
    requests: mpsc::UnboundedSender<Request>,
    turns: mpsc::UnboundedSender<Turn>,
    ws_turns: Mutex<Option<mpsc::UnboundedReceiver<Turn>>>,
    subscription: Mutex<Option<Value>>,
    update_reply: UpdateReply,
    slow_interrupt: bool,
}

async fn handle_conn(mut stream: TcpStream, gateway: Arc<Gateway>) {
    let mut buf = Vec::new();
    while let Some((head, body)) = read_request(&mut stream, &mut buf).await {
        let reply = match request_path(&head) {
            "/ws" => {
                serve_ws(stream, &head, &gateway).await;
                return;
            }
            "/api/health" => {
                r#"{"service":"wing-gateway","status":"ok","version":"test","uptime":1}"#
            }
            "/api/settings/status" => r#"{"valid":true,"setup_mode":false,"problems":[]}"#,
            "/api/session/create" => {
                let created =
                    json!({"session_id": SESSION, "template_name": "default", "backend": "memory"});
                send_json(&mut stream, &created.to_string()).await.unwrap();
                continue;
            }
            "/api/session/subscribe" => {
                *gateway.subscription.lock().unwrap() = Some(session_body(&body));
                HTTP_OK
            }
            "/api/session/send" => {
                let payload = session_body(&body);
                let prompt = payload["content"].as_str().unwrap().to_owned();
                gateway.requests.send(Request::Send(prompt)).unwrap();
                gateway.turns.send(Turn::Start).unwrap();
                r#"{"ok":true,"request_id":"fake"}"#
            }
            "/api/session/update" => {
                assert_eq!(session_body(&body)["model_id"], MODEL);
                send_update(&mut stream, &gateway).await;
                continue;
            }
            "/api/session/interrupt" => {
                session_body(&body);
                gateway.requests.send(Request::Interrupt).unwrap();
                if gateway.slow_interrupt {
                    // Keep HTTP open without an acknowledgement or an interrupted event.
                    while read_request(&mut stream, &mut buf).await.is_some() {}
                    return;
                }
                gateway.turns.send(Turn::Interrupted).unwrap();
                HTTP_OK
            }
            path => panic!("unexpected request: {path}"),
        };
        if send_json(&mut stream, reply).await.is_err() {
            return;
        }
    }
}

fn session_body(body: &[u8]) -> Value {
    let payload: Value = serde_json::from_slice(body).unwrap();
    assert_eq!(payload["session_id"], SESSION, "{payload}");
    payload
}

async fn send_update(stream: &mut TcpStream, gateway: &Gateway) {
    if matches!(gateway.update_reply, UpdateReply::Split) {
        let split = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
            HTTP_OK.len(),
            HTTP_OK.strip_suffix('}').unwrap()
        );
        stream.write_all(split.as_bytes()).await.unwrap();
    }
    let (release, wait) = oneshot::channel();
    gateway.requests.send(Request::Update(release)).unwrap();
    if wait.await.is_err() {
        return;
    }
    match gateway.update_reply {
        UpdateReply::Success => send_json(stream, HTTP_OK).await.unwrap(),
        UpdateReply::Split => stream.write_all(b"}").await.unwrap(),
        UpdateReply::BadModel => {
            send_json_with_status(
                stream,
                "400 Bad Request",
                r#"{"detail":"unknown model id mock-b"}"#,
            )
            .await
            .unwrap();
        }
    }
}

async fn serve_ws(stream: TcpStream, head: &str, gateway: &Gateway) {
    let mut ws = upgrade_websocket(stream, head).await.unwrap();
    let mut turns = gateway.ws_turns.lock().unwrap().take().unwrap();
    send_connected(&mut ws, "fake").await.unwrap();
    let mut active = false;
    loop {
        let event = tokio::select! {
            Some(turn) = turns.recv() => turn,
            frame = ws.next() => match frame {
                Some(Ok(_)) => continue,
                _ => return,
            },
        };
        let subscription = gateway.subscription.lock().unwrap().clone();
        let mut output = ScriptedEvents {
            ws: &mut ws,
            subscription: subscription.as_ref(),
        };
        let events = match event {
            Turn::Start => {
                active = true;
                vec![
                    json!({"type":"turn_started"}),
                    json!({"type":"assistant_turn","uuid":"a-1","content_blocks":[{"type":"text","text":"work"}],"model":"mock-a","stop_reason":"end_turn"}),
                ]
            }
            Turn::Interrupted if active => {
                active = false;
                vec![json!({"type":"interrupted","dropped_request_ids":[]})]
            }
            Turn::Finish(settled) => {
                settled.send(active).unwrap();
                if active {
                    active = false;
                    vec![
                        json!({"type":"turn_result","uuid":"r-1","subtype":"success","is_error":false,"num_turns":1,"result":"done"}),
                        json!({"type":"done"}),
                    ]
                } else {
                    vec![]
                }
            }
            Turn::Interrupted => vec![],
        };
        for mut event in events {
            event["session_id"] = json!(SESSION);
            event["created_at"] = json!("2026-01-01T00:00:00+00:00");
            event["request_id"] = json!("fake");
            output.send(event).await.unwrap();
        }
    }
}

struct Fixture {
    home: PathBuf,
    child: Child,
    stdin: Option<ChildStdin>,
    stdout: Lines<BufReader<ChildStdout>>,
    frames: Vec<Value>,
    requests: mpsc::UnboundedReceiver<Request>,
    turns: mpsc::UnboundedSender<Turn>,
}

impl Fixture {
    async fn start(tag: &str, update_reply: UpdateReply, slow_interrupt: bool) -> Self {
        let (requests, request_rx) = mpsc::unbounded_channel();
        let (turns, turn_rx) = mpsc::unbounded_channel();
        let gateway = Arc::new(Gateway {
            requests,
            turns: turns.clone(),
            ws_turns: Mutex::new(Some(turn_rx)),
            subscription: Mutex::default(),
            update_reply,
            slow_interrupt,
        });
        let (home, _) = start_fake_gateway("wing-model-interrupt", tag, gateway, handle_conn).await;
        let mut child = wing_command(
            &[
                "--input-format",
                "stream-json",
                "--output-format",
                "stream-json",
            ],
            &home,
        )
        .env("HOME", &home)
        .current_dir(&home)
        .stdin(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .unwrap();
        let stdin = child.stdin.take();
        let stdout = BufReader::new(child.stdout.take().unwrap()).lines();
        let mut fixture = Self {
            home,
            child,
            stdin,
            stdout,
            frames: vec![],
            requests: request_rx,
            turns,
        };
        fixture.write(user("first")).await;
        fixture
            .read_until(STARTUP, "assistant", |f| f["type"] == "assistant")
            .await;
        assert!(
            matches!(fixture.request("first user message").await, Request::Send(text) if text == "first")
        );
        fixture
    }

    async fn write(&mut self, frame: Value) {
        self.stdin
            .as_mut()
            .unwrap()
            .write_all(format!("{frame}\n").as_bytes())
            .await
            .unwrap();
    }

    async fn request(&mut self, what: &str) -> Request {
        timeout(GATE, self.requests.recv())
            .await
            .unwrap_or_else(|_| panic!("gateway did not receive {what}"))
            .expect("gateway observation channel closed")
    }

    async fn attempt_natural_finish(&self) -> bool {
        let (settled, result) = oneshot::channel();
        self.turns.send(Turn::Finish(settled)).unwrap();
        timeout(GATE, result)
            .await
            .expect("gateway did not process natural completion")
            .unwrap()
    }

    async fn start_switch(&mut self) -> oneshot::Sender<()> {
        self.write(control(
            "m",
            json!({"subtype": "set_model", "model": MODEL}),
        ))
        .await;
        let Request::Update(release) = self.request("model update").await else {
            panic!("expected model update");
        };
        release
    }

    async fn interrupt(&mut self) {
        self.write(control("i", json!({"subtype":"interrupt"})))
            .await;
    }

    async fn read_until(
        &mut self,
        limit: Duration,
        what: &str,
        is_target: impl Fn(&Value) -> bool,
    ) {
        timeout(limit, async {
            while let Some(line) = self.stdout.next_line().await.unwrap() {
                let frame: Value =
                    serde_json::from_str(&line).unwrap_or_else(|err| panic!("{err}: {line}"));
                let found = is_target(&frame);
                self.frames.push(frame);
                if found {
                    return;
                }
            }
            panic!("stdout closed while waiting for {what}: {:?}", self.frames);
        })
        .await
        .unwrap_or_else(|_| panic!("timed out waiting for {what}: {:?}", self.frames));
    }

    async fn observed_interrupt(&mut self, has_event: bool) {
        assert!(matches!(
            self.request("interrupt while update response was held")
                .await,
            Request::Interrupt
        ));
        self.read_until(GATE, "interrupt acknowledgement", |f| response_to(f, "i"))
            .await;
        assert_eq!(self.response("i")["subtype"], "success");
        if has_event && !self.frames.iter().any(is_result) {
            self.read_until(GATE, "terminal frame from interrupted event", is_result)
                .await;
        }
        if has_event {
            self.assert_result("aborted_streaming");
        }
        assert!(
            !self.frames.iter().any(|f| response_to(f, "m")),
            "model answered before release"
        );
    }

    fn response(&self, id: &str) -> &Value {
        let matches: Vec<_> = self.frames.iter().filter(|f| response_to(f, id)).collect();
        assert_eq!(
            matches.len(),
            1,
            "expected one response for {id}: {:?}",
            self.frames
        );
        &matches[0]["response"]
    }

    fn assert_result(&self, reason: &str) {
        let results: Vec<_> = self.frames.iter().filter(|f| is_result(f)).collect();
        assert_eq!(results.len(), 1, "{:?}", self.frames);
        assert_eq!(results[0]["terminal_reason"], reason, "{}", results[0]);
    }

    async fn finish(&mut self) {
        self.stdin.take();
        let status = self.drain_and_wait().await;
        assert!(status.success(), "unexpected exit status: {status}");
    }

    async fn drain_and_wait(&mut self) -> ExitStatus {
        let status = timeout(GATE, async {
            while let Some(line) = self.stdout.next_line().await.unwrap() {
                self.frames.push(serde_json::from_str(&line).unwrap());
            }
            self.child.wait().await.unwrap()
        })
        .await
        .expect("resident process did not exit after stdin closed");
        assert!(matches!(
            self.requests.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        ));
        status
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = self.child.start_kill();
        let _ = std::fs::remove_dir_all(&self.home);
    }
}

fn user(text: &str) -> Value {
    json!({"type":"user", "message":{"role":"user","content":text}})
}

fn control(id: &str, request: Value) -> Value {
    json!({"type":"control_request", "request_id":id, "request":request})
}

fn response_to(frame: &Value, id: &str) -> bool {
    frame["type"] == "control_response" && frame["response"]["request_id"] == id
}

fn is_result(frame: &Value) -> bool {
    frame["type"] == "result"
}

async fn gated_interrupt(tag: &str, reply: UpdateReply) {
    let mut f = Fixture::start(tag, reply, false).await;
    let release = f.start_switch().await;
    if matches!(reply, UpdateReply::Split) {
        f.write(serde_json::from_str(KEEP_ALIVE).unwrap()).await;
    }
    f.interrupt().await;
    f.stdin.take();
    f.observed_interrupt(true).await;
    release.send(()).unwrap();
    f.finish().await;
    assert_eq!(f.response("i")["subtype"], "success");
    let model = f.response("m");
    match reply {
        UpdateReply::Success | UpdateReply::Split => assert_eq!(model["subtype"], "success"),
        UpdateReply::BadModel => {
            assert_eq!(model["subtype"], "error");
            assert!(
                model["error"]
                    .as_str()
                    .unwrap()
                    .contains("unknown model id mock-b")
            );
        }
    }
    f.assert_result("aborted_streaming");
}

#[tokio::test]
async fn interrupt_completes_before_update_success() {
    gated_interrupt("success", UpdateReply::Success).await;
}

#[tokio::test]
async fn interrupt_completes_before_split_update_body() {
    gated_interrupt("split", UpdateReply::Split).await;
}

#[tokio::test]
async fn interrupt_completes_before_update_error() {
    gated_interrupt("error", UpdateReply::BadModel).await;
}

#[tokio::test]
async fn interrupted_turn_cannot_complete_naturally_before_update_releases() {
    let mut f = Fixture::start("natural", UpdateReply::Success, false).await;
    let release = f.start_switch().await;
    f.interrupt().await;
    f.observed_interrupt(true).await;
    assert!(
        !f.attempt_natural_finish().await,
        "interrupted turn was still active"
    );
    release.send(()).unwrap();
    f.finish().await;

    f.assert_result("aborted_streaming");
    assert_eq!(f.response("m")["subtype"], "success");
}

#[tokio::test]
async fn next_turn_still_completes_after_interrupt_and_model_responses() {
    let mut f = Fixture::start("next-turn", UpdateReply::Success, false).await;
    let release = f.start_switch().await;
    f.interrupt().await;
    f.observed_interrupt(true).await;
    release.send(()).unwrap();
    f.read_until(GATE, "model response", |frame| response_to(frame, "m"))
        .await;
    f.write(user("second")).await;
    assert!(
        matches!(f.request("second user message").await, Request::Send(text) if text == "second")
    );
    f.read_until(GATE, "second assistant", |frame| {
        frame["type"] == "assistant"
    })
    .await;
    assert!(f.attempt_natural_finish().await);
    f.finish().await;

    let results: Vec<_> = f.frames.iter().filter(|frame| is_result(frame)).collect();
    assert_eq!(results.len(), 2, "{:?}", f.frames);
    assert_eq!(results[0]["terminal_reason"], "aborted_streaming");
    assert_eq!(results[1]["subtype"], "success");
    assert_eq!(f.response("m")["subtype"], "success");
    assert_eq!(f.response("i")["subtype"], "success");
}

#[tokio::test]
async fn held_update_keeps_its_original_deadline_after_interrupt() {
    let mut f = Fixture::start("timeout-after-interrupt", UpdateReply::Success, false).await;
    let started = Instant::now();
    let held = f.start_switch().await;
    let arrived = Instant::now();
    tokio::time::sleep(Duration::from_secs(4)).await;
    f.interrupt().await;
    f.observed_interrupt(true).await;
    f.stdin.take();

    let remaining = Duration::from_secs(18).saturating_sub(arrived.elapsed());
    f.read_until(remaining, "model timeout", |frame| response_to(frame, "m"))
        .await;
    assert!(started.elapsed() >= Duration::from_secs(15));
    assert!(arrived.elapsed() < Duration::from_secs(18));
    assert_eq!(f.response("m")["error"], "model switch timed out after 15s");
    drop(held);
    f.finish().await;
    f.assert_result("aborted_streaming");
}

#[tokio::test]
async fn continuous_keep_alives_do_not_extend_the_update_deadline() {
    let mut f = Fixture::start("keep-alives", UpdateReply::Success, false).await;
    let started = Instant::now();
    let held = f.start_switch().await;
    let mut stdin = f.stdin.take().unwrap();
    let feed = async {
        let mut beats = tokio::time::interval(Duration::from_millis(25));
        loop {
            beats.tick().await;
            stdin
                .write_all(format!("{KEEP_ALIVE}\n").as_bytes())
                .await
                .unwrap();
        }
    };
    tokio::select! {
        _ = feed => unreachable!(),
        _ = f.read_until(Duration::from_secs(18), "model timeout during heartbeats", |frame| response_to(frame, "m")) => {},
    }
    assert!(started.elapsed() >= Duration::from_secs(15));
    assert_eq!(f.response("m")["error"], "model switch timed out after 15s");

    drop(held);
    f.stdin = Some(stdin);
    f.interrupt().await;
    assert!(matches!(
        f.request("interrupt after model timeout").await,
        Request::Interrupt
    ));
    f.finish().await;
    assert_eq!(f.response("i")["subtype"], "success");
    f.assert_result("aborted_streaming");
}

#[tokio::test]
async fn slow_interrupt_acknowledges_at_its_deadline_without_a_terminal_event() {
    let mut f = Fixture::start("slow-interrupt", UpdateReply::Success, true).await;
    let release = f.start_switch().await;
    let started = Instant::now();
    f.interrupt().await;
    f.observed_interrupt(false).await;
    assert!(started.elapsed() >= Duration::from_secs(2));
    assert!(!f.frames.iter().any(is_result), "{:?}", f.frames);
    release.send(()).unwrap();
    assert!(f.attempt_natural_finish().await);
    f.finish().await;

    let results: Vec<_> = f.frames.iter().filter(|frame| is_result(frame)).collect();
    assert_eq!(results.len(), 1, "{:?}", f.frames);
    assert_eq!(results[0]["subtype"], "success");
    assert_eq!(f.response("m")["subtype"], "success");
}

#[tokio::test]
async fn stdin_read_error_during_update_preserves_both_responses() {
    let mut f = Fixture::start("read-error", UpdateReply::Split, false).await;
    let release = f.start_switch().await;
    f.interrupt().await;
    f.stdin
        .as_mut()
        .unwrap()
        .write_all(b"\xff\n")
        .await
        .unwrap();
    f.observed_interrupt(true).await;
    release.send(()).unwrap();

    // Leave the pipe open so the reader only stops because of the invalid UTF-8 line.
    assert!(f.drain_and_wait().await.code().is_some());
    let logged = std::fs::read_dir(f.home.join("tui/logs"))
        .unwrap()
        .filter_map(Result::ok)
        .any(|entry| {
            std::fs::read_to_string(entry.path())
                .is_ok_and(|log| log.contains("reading stdin failed"))
        });
    assert!(logged, "stdin reader must report the invalid UTF-8 line");
    assert_eq!(f.response("m")["subtype"], "success");
    assert_eq!(f.response("i")["subtype"], "success");
    f.assert_result("aborted_streaming");
}
