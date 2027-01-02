//! Exercise text `wing info` through real stdout pipes and a controllable gateway.

use std::path::PathBuf;
use std::process::Output;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::process::Command;
use tokio::sync::Notify;
use tokio::time::{Instant, sleep, sleep_until, timeout};
use wing_api_client::models::UsageMeasures;

mod common;

use common::e2e::{read_head, request_target, start_fake_gateway, wing_command};

const INFO: &str = "/api/session/info?session_id=case45";
const USAGE: &str = "/api/usage?since=all&group_by=session&session_id=case45&tree=true&limit=200";
const WATCHDOG: Duration = Duration::from_secs(6);
const BODY: &str = concat!(
    "model:               fake\n",
    "api_url:             http://127.0.0.1\n",
    "status:              idle\n",
    "thinking:            false\n",
    "reasoning_effort:    high\n",
    "yolo:                false\n",
    "session_name:        probe\n",
    "parent:              root-case45\n",
    "tags:                test, isolated\n",
    "workdir:             /synthetic\n",
    "tools:               Read\n",
    "\ncontext:\n",
    "  messages:           12\n",
    "  total_tokens:       1234\n",
    "  context_window:     128000\n",
);
const TIMED_OUT: &str = "wing info: usage unavailable (timed out after 2s). See `wing usage`.\n";
const REQUEST_FAILED: &str = "wing info: usage unavailable (request failed)\n";
const ERROR_BODY: &str = r#"{"detail":"synthetic gateway marker"}"#;

#[derive(Clone, Copy, Debug)]
enum Reply {
    Ready,
    Gated,
    NoHeaders,
    PartialSuccess,
    PartialError,
    Drip,
    Late,
    Staged,
    Missing,
    Unavailable,
    BadJson,
    Zero,
    MainFailure,
}

struct State {
    reply: Reply,
    requests: Mutex<Vec<(String, Instant)>>,
    requested: Notify,
    release: Notify,
    late_attempt: Notify,
    started_late_body: AtomicBool,
    drip_chunks: AtomicUsize,
}

struct Stub {
    home: PathBuf,
    state: Arc<State>,
}

impl Stub {
    async fn start(reply: Reply) -> Self {
        static NEXT_STUB_ID: AtomicUsize = AtomicUsize::new(0);
        let id = NEXT_STUB_ID.fetch_add(1, Ordering::Relaxed);
        let state = Arc::new(State {
            reply,
            requests: Mutex::default(),
            requested: Notify::new(),
            release: Notify::new(),
            late_attempt: Notify::new(),
            started_late_body: AtomicBool::default(),
            drip_chunks: AtomicUsize::default(),
        });
        let (home, _) = start_fake_gateway(
            "wing-info-deadline",
            &format!("{reply:?}-{id}"),
            state.clone(),
            handle,
        )
        .await;
        Self { home, state }
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut command = wing_command(args, &self.home);
        command
            .env_clear()
            .env("HOME", &self.home)
            .env("USERPROFILE", &self.home)
            .env("WING_HOME", &self.home)
            .env("WING_GATEWAY_CMD", self.home.join("missing-gateway"));
        if let Some(profile) = std::env::var_os("LLVM_PROFILE_FILE") {
            command.env("LLVM_PROFILE_FILE", profile);
        }
        command
    }

    async fn output(&self, args: &[&str]) -> Output {
        let child = self.command(args).spawn().unwrap();
        timeout(WATCHDOG, child.wait_with_output())
            .await
            .expect("wing info exceeded its process watchdog")
            .unwrap()
    }

    fn assert_requests(&self, expected: &[&str]) {
        let requests = self.state.requests.lock().unwrap();
        let actual: Vec<_> = requests.iter().map(|(target, _)| target.as_str()).collect();
        assert_eq!(actual, expected);
    }

    fn usage_started_at(&self) -> Instant {
        self.state.requests.lock().unwrap()[1].1
    }
}

impl Drop for Stub {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.home);
    }
}

async fn respond(
    stream: &mut TcpStream,
    status: &str,
    body: &str,
    length: usize,
) -> std::io::Result<()> {
    let response = format!(
        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\n\
         Content-Length: {length}\r\nConnection: close\r\n\r\n{body}"
    );
    stream.write_all(response.as_bytes()).await
}

async fn handle(mut stream: TcpStream, state: Arc<State>) {
    let Some(head) = read_head(&mut stream, &mut Vec::new()).await else {
        return;
    };
    let target = request_target(&head);
    let arrived = Instant::now();
    if target != "/api/health" {
        state
            .requests
            .lock()
            .unwrap()
            .push((target.to_owned(), arrived));
    }
    let (status, body) = match target {
        "/api/health" => (
            "200 OK",
            json!({"service": "wing-gateway", "status": "ok", "version": "test", "uptime": 1})
                .to_string(),
        ),
        INFO if matches!(state.reply, Reply::MainFailure) => {
            ("503 Unavailable", ERROR_BODY.to_owned())
        }
        INFO => ("200 OK", info_body()),
        USAGE => {
            state.requested.notify_one();
            match state.reply {
                Reply::Gated => state.release.notified().await,
                Reply::NoHeaders => {
                    wait_for_disconnect(&mut stream).await;
                    return;
                }
                Reply::PartialSuccess | Reply::PartialError => {
                    let status = if matches!(state.reply, Reply::PartialError) {
                        "503 Unavailable"
                    } else {
                        "200 OK"
                    };
                    if respond(&mut stream, status, "{", 1024).await.is_ok() {
                        wait_for_disconnect(&mut stream).await;
                    }
                    return;
                }
                Reply::Drip => {
                    if respond(&mut stream, "200 OK", "{", 1024).await.is_ok() {
                        loop {
                            sleep(Duration::from_millis(400)).await;
                            if stream.write_all(b" ").await.is_err() {
                                break;
                            }
                            state.drip_chunks.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                    return;
                }
                Reply::Late | Reply::Staged => {
                    let finish_after = if matches!(state.reply, Reply::Staged) {
                        // Each stage fits within 2s on its own, but together they exceed it.
                        sleep_until(arrived + Duration::from_millis(1200)).await;
                        Duration::from_millis(2650)
                    } else {
                        Duration::from_secs(4)
                    };
                    let body = usage_body(false);
                    if respond(&mut stream, "200 OK", "{", body.len())
                        .await
                        .is_ok()
                    {
                        state.started_late_body.store(true, Ordering::Relaxed);
                        sleep_until(arrived + finish_after).await;
                        let _ = stream.write_all(&body.as_bytes()[1..]).await;
                    }
                    state.late_attempt.notify_one();
                    return;
                }
                Reply::Missing => {
                    let _ =
                        respond(&mut stream, "404 Not Found", ERROR_BODY, ERROR_BODY.len()).await;
                    return;
                }
                Reply::Unavailable => {
                    let _ =
                        respond(&mut stream, "503 Unavailable", ERROR_BODY, ERROR_BODY.len()).await;
                    return;
                }
                Reply::BadJson => {
                    let _ = respond(&mut stream, "200 OK", "{", 1).await;
                    return;
                }
                Reply::Ready | Reply::Zero | Reply::MainFailure => {}
            }
            ("200 OK", usage_body(matches!(state.reply, Reply::Zero)))
        }
        _ => ("404 Not Found", ERROR_BODY.to_owned()),
    };
    let _ = respond(&mut stream, status, &body, body.len()).await;
}

async fn wait_for_disconnect(stream: &mut TcpStream) {
    let _ = stream.read(&mut [0]).await;
}

fn info_body() -> String {
    json!({
        "model": "fake", "api_url": "http://127.0.0.1", "tools": ["Read"],
        "total_tokens": 1234, "context_window_tokens": 128000, "thinking": false,
        "yolo": false, "session_name": "probe", "status": "idle", "reasoning_effort": "high",
        "parent_session_id": "root-case45", "tags": ["test", "isolated"], "workdir": "/synthetic",
        "context_stats": {"message_count": 12, "total_tokens": 1234},
        "usage": {"turns": 3, "llm_calls": 5, "tool_calls": 7, "user_messages": 3,
                  "human_messages": 2, "prompt_tokens": 1200, "completion_tokens": 10,
                  "cached_tokens": 900, "llm_time_ms": 1000, "tool_time_ms": 500},
    })
    .to_string()
}

fn usage_body(zero: bool) -> String {
    let totals = if zero {
        UsageMeasures::default()
    } else {
        UsageMeasures {
            sessions: 1,
            user_messages: 4,
            human_messages: 2,
            llm_calls: 3,
            tool_calls: 6,
            prompt_tokens: 1200,
            completion_tokens: 10,
            cached_tokens: 900,
            llm_time_ms: 1000,
            tool_time_ms: 500,
            ..UsageMeasures::default()
        }
    };
    let mut own = json!(totals);
    own["key"] = json!("case45");
    json!({"range": {"since": "all", "until": "2026-10-23"}, "group_by": "session",
           "totals": totals, "rows": [own], "truncated": false})
    .to_string()
}

fn assert_degraded(output: Output, warning: &str) {
    assert!(output.status.success(), "{output:?}");
    assert_eq!(output.stdout, BODY.as_bytes());
    assert_eq!(output.stderr, warning.as_bytes());
}

#[tokio::test]
async fn entire_body_is_readable_while_usage_is_held() {
    let fast = Stub::start(Reply::Ready).await;
    let expected = fast.output(&["info", "case45"]).await;
    assert!(expected.status.success(), "{expected:?}");
    assert!(expected.stderr.is_empty(), "{expected:?}");
    let fast_text = std::str::from_utf8(&expected.stdout).unwrap();
    assert!(fast_text.starts_with(BODY));
    assert!(
        fast_text.contains("usage:\n  messages:           3"),
        "{fast_text}"
    );
    assert!(fast_text.contains("(75.00% cached)"), "{fast_text}");
    fast.assert_requests(&[INFO, USAGE]);

    let stub = Stub::start(Reply::Gated).await;
    let mut child = stub.command(&["info", "case45"]).spawn().unwrap();
    let mut stdout = child.stdout.take().unwrap();
    timeout(WATCHDOG, stub.state.requested.notified())
        .await
        .expect("wing never requested usage");
    let mut text = vec![0; BODY.len()];
    timeout(Duration::from_secs(1), stdout.read_exact(&mut text))
        .await
        .expect("session detail was blocked while the usage response was held")
        .unwrap();
    assert_eq!(text, BODY.as_bytes());

    sleep_until(stub.usage_started_at() + Duration::from_millis(1050)).await;
    stub.state.release.notify_one();
    let (read, output) = timeout(WATCHDOG, async {
        tokio::join!(stdout.read_to_end(&mut text), child.wait_with_output())
    })
    .await
    .expect("wing did not finish after the usage response was released");
    read.unwrap();
    let output = output.unwrap();
    assert!(output.status.success(), "{output:?}");
    assert_eq!(output.stderr, expected.stderr);
    assert_eq!(text, expected.stdout);
    stub.assert_requests(&[INFO, USAGE]);
}

#[tokio::test]
async fn slow_headers_and_bodies_share_one_deadline() {
    for reply in [
        Reply::NoHeaders,
        Reply::PartialSuccess,
        Reply::PartialError,
        Reply::Drip,
        Reply::Late,
        Reply::Staged,
    ] {
        let stub = Stub::start(reply).await;
        let output = stub.output(&["info", "case45"]).await;
        stub.assert_requests(&[INFO, USAGE]);
        let elapsed = stub.usage_started_at().elapsed();
        assert!(
            (Duration::from_millis(1500)..=Duration::from_millis(3500)).contains(&elapsed),
            "{reply:?} took {elapsed:?}: {output:?}"
        );
        assert_degraded(output, TIMED_OUT);
        if matches!(reply, Reply::Drip) {
            assert!(stub.state.drip_chunks.load(Ordering::Relaxed) >= 3);
        }
        if matches!(reply, Reply::Late | Reply::Staged) {
            assert!(stub.state.started_late_body.load(Ordering::Relaxed));
            timeout(WATCHDOG, stub.state.late_attempt.notified())
                .await
                .unwrap();
        }
    }
}

#[tokio::test]
async fn request_failures_warn_once_and_zero_flow_stays_successful() {
    for reply in [Reply::Missing, Reply::Unavailable, Reply::BadJson] {
        let stub = Stub::start(reply).await;
        let output = stub.output(&["info", "case45"]).await;
        stub.assert_requests(&[INFO, USAGE]);
        assert!(
            stub.usage_started_at().elapsed() < Duration::from_millis(1500),
            "{reply:?} was not reported promptly"
        );
        assert_degraded(output, REQUEST_FAILED);
    }

    let stub = Stub::start(Reply::Zero).await;
    let output = stub.output(&["info", "case45"]).await;
    assert!(output.status.success(), "{output:?}");
    assert!(output.stderr.is_empty(), "{output:?}");
    let text = String::from_utf8(output.stdout).unwrap();
    assert!(text.starts_with(BODY), "{text}");
    assert!(text.contains("(no audit flow; ledger: 3 turns"), "{text}");
    stub.assert_requests(&[INFO, USAGE]);
}

#[tokio::test]
async fn json_and_main_failure_do_not_request_usage() {
    let stub = Stub::start(Reply::Ready).await;
    let output = stub.output(&["info", "case45", "--json"]).await;
    assert!(output.status.success(), "{output:?}");
    assert!(output.stderr.is_empty(), "{output:?}");
    let info: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(info["session_name"], "probe");
    assert_eq!(info["usage"]["turns"], 3);
    assert!(info.get("usage_block").is_none());
    stub.assert_requests(&[INFO]);

    let stub = Stub::start(Reply::MainFailure).await;
    let output = stub.output(&["info", "case45"]).await;
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert!(output.stdout.is_empty(), "{output:?}");
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(stderr.starts_with("wing info error:"), "{stderr}");
    assert!(stderr.contains("503"), "{stderr}");
    assert_eq!(stderr.lines().count(), 1, "{stderr}");
    stub.assert_requests(&[INFO]);
}

#[cfg(unix)]
#[tokio::test]
async fn closed_stdout_exits_with_sigpipe_before_requesting_usage() {
    use std::os::unix::process::ExitStatusExt;

    let stub = Stub::start(Reply::NoHeaders).await;
    let child = stub
        .command(&["info", "case45"])
        .stdout(common::e2e::closed_stdout())
        .spawn()
        .unwrap();
    let output = timeout(WATCHDOG, child.wait_with_output())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(output.status.signal(), Some(libc::SIGPIPE), "{output:?}");
    assert!(output.stderr.is_empty(), "{output:?}");
    stub.assert_requests(&[INFO]);
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn stdout_write_failure_is_reported_without_requesting_usage() {
    let stub = Stub::start(Reply::NoHeaders).await;
    let full = full_device();
    let child = stub
        .command(&["info", "case45"])
        .stdout(full)
        .spawn()
        .unwrap();
    let output = timeout(WATCHDOG, child.wait_with_output())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(
        stderr.starts_with("wing info error: could not write session details:"),
        "{stderr}"
    );
    assert_eq!(stderr.lines().count(), 1, "{stderr}");
    stub.assert_requests(&[INFO]);
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn stderr_write_failure_preserves_the_successful_session_details() {
    for reply in [Reply::Unavailable, Reply::NoHeaders] {
        let stub = Stub::start(reply).await;
        let child = stub
            .command(&["info", "case45"])
            .stderr(full_device())
            .spawn()
            .unwrap();
        let output = timeout(WATCHDOG, child.wait_with_output())
            .await
            .unwrap()
            .unwrap();
        assert!(output.status.success(), "{reply:?}: {output:?}");
        assert_eq!(output.stdout, BODY.as_bytes());
        stub.assert_requests(&[INFO, USAGE]);
    }
}

#[cfg(target_os = "linux")]
fn full_device() -> std::fs::File {
    std::fs::File::options()
        .write(true)
        .open("/dev/full")
        .unwrap()
}
