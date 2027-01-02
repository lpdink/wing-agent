//! Exercise configuration preflight through the stdio, ACP and TUI entry points.
//!
//! For stdio and ACP, an unusable config must produce a single stderr report and
//! exit 78 without writing protocol bytes to stdout or attempting a handshake.

use std::path::PathBuf;
use std::process::Output;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::process::Command;
use tokio::sync::mpsc;
use tokio::time::{Instant, sleep_until, timeout, timeout_at};

mod common;

use common::e2e::{
    RUN_TIMEOUT, read_request, request_path, send_json_with_status, start_fake_gateway,
    wing_command,
};

const FRONTENDS: [&[&str]; 2] = [&["-p", "hi"], &["acp"]];
const EXIT_GRACE: Duration = Duration::from_secs(3);
const CONFIG_PATH: &str = "/tmp/wing-e2e/core/config.yaml";
const GET_BODY: &str = r#"{"values":{},"secrets":{},"fingerprint":"fp-1",
    "problems":[],"setup_mode":true,"config_path":"/tmp/wing-e2e/core/config.yaml"}"#;
const GET_REQUESTS: [&str; 3] = ["/api/health", "/api/settings/status", "/api/settings/get"];

#[derive(Clone, Copy)]
enum Mode {
    Unusable,
    Usable,
    OtherService,
    Setup503,
    Status500,
    Status503,
}

#[derive(Clone, Copy)]
enum GetReply {
    Success,
    Timely,
    Error,
    BadJson,
    NoHeaders,
    PartialBody,
    Late,
    LateBody,
}

type Requests = Arc<Mutex<Vec<String>>>;

#[derive(Clone)]
struct Fixture {
    mode: Mode,
    get_reply: GetReply,
    requests: Requests,
    get_seen: mpsc::UnboundedSender<Instant>,
}

async fn handle_conn(mut stream: TcpStream, fixture: Fixture) {
    let mut buf = Vec::new();
    while let Some((head, _body)) = read_request(&mut stream, &mut buf).await {
        let path = request_path(&head);
        fixture.requests.lock().unwrap().push(path.to_owned());

        if path == "/ws" {
            let _ = stream
                .write_all(b"HTTP/1.1 400 Bad Request\r\nConnection: close\r\n\r\n")
                .await;
            return;
        }

        let (status, body) = match path {
            "/api/health" if matches!(fixture.mode, Mode::OtherService) => (
                "200 OK",
                r#"{"service":"fixture-service","status":"ok","version":"test","uptime":1}"#,
            ),
            "/api/health" => (
                "200 OK",
                r#"{"service":"wing-gateway","status":"ok","version":"test","uptime":1}"#,
            ),
            "/api/settings/status" => match fixture.mode {
                Mode::Unusable => (
                    "200 OK",
                    r#"{"valid":false,"setup_mode":true,"fingerprint":"fp-1",
                        "problems":[{"path":"providers","kind":"empty_list",
                        "message":"providers list cannot be empty","hint":null}]}"#,
                ),
                Mode::Usable | Mode::OtherService => (
                    "200 OK",
                    r#"{"valid":true,"setup_mode":false,"fingerprint":"fp-1","problems":[]}"#,
                ),
                Mode::Setup503 => (
                    "503 Service Unavailable",
                    r#"{"error":"setup_mode","detail":"fixture setup mode"}"#,
                ),
                Mode::Status500 => (
                    "500 Internal Server Error",
                    r#"{"detail":"fixture status failure"}"#,
                ),
                Mode::Status503 => (
                    "503 Service Unavailable",
                    r#"{"detail":"fixture status failure"}"#,
                ),
            },
            "/api/settings/get" => {
                let received = Instant::now();
                match fixture.get_reply {
                    GetReply::Success => ("200 OK", GET_BODY),
                    GetReply::Timely => {
                        sleep_until(received + Duration::from_millis(600)).await;
                        ("200 OK", GET_BODY)
                    }
                    GetReply::Error => ("500 Internal Server Error", r#"{"detail":"get failure"}"#),
                    GetReply::BadJson => ("200 OK", "invalid JSON"),
                    GetReply::NoHeaders => {
                        let _ = fixture.get_seen.send(received);
                        continue;
                    }
                    GetReply::PartialBody | GetReply::LateBody => {
                        let delayed = matches!(fixture.get_reply, GetReply::LateBody);
                        let _ = fixture.get_seen.send(received);
                        if delayed {
                            sleep_until(received + Duration::from_millis(600)).await;
                        }
                        let (prefix, suffix) = GET_BODY.split_at(GET_BODY.len() - 1);
                        let partial = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\
                             Content-Length: {}\r\nConnection: keep-alive\r\n\r\n{prefix}",
                            GET_BODY.len(),
                        );
                        if stream.write_all(partial.as_bytes()).await.is_err() {
                            return;
                        }
                        if delayed {
                            // Waiting for headers and waiting for the last byte share one budget.
                            sleep_until(received + Duration::from_millis(1400)).await;
                            let _ = stream.write_all(suffix.as_bytes()).await;
                        }
                        continue;
                    }
                    GetReply::Late => {
                        let _ = fixture.get_seen.send(received);
                        sleep_until(received + EXIT_GRACE).await;
                        ("200 OK", GET_BODY)
                    }
                }
            }
            _ => ("404 Not Found", "{}"),
        };
        if send_json_with_status(&mut stream, status, body)
            .await
            .is_err()
        {
            return;
        }
    }
}

struct Stub {
    home: PathBuf,
    port: u16,
    requests: Requests,
    get_seen: mpsc::UnboundedReceiver<Instant>,
}

impl Stub {
    async fn start(mode: Mode, tag: &str) -> Self {
        Self::with_get(mode, GetReply::Success, tag).await
    }

    async fn with_get(mode: Mode, get_reply: GetReply, tag: &str) -> Self {
        let requests = Requests::default();
        let (get_seen, received) = mpsc::unbounded_channel();
        let fixture = Fixture {
            mode,
            get_reply,
            requests: Arc::clone(&requests),
            get_seen,
        };
        let (home, port) = start_fake_gateway("wing-setup-e2e", tag, fixture, handle_conn).await;
        Self {
            home,
            port,
            requests,
            get_seen: received,
        }
    }

    fn isolate(&self, command: &mut Command) {
        command
            .env_clear()
            .env("HOME", &self.home)
            .env("WING_HOME", &self.home)
            .current_dir(&self.home);
        if let Some(profile) = std::env::var_os("LLVM_PROFILE_FILE") {
            command.env("LLVM_PROFILE_FILE", profile);
        }
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut command = wing_command(args, &self.home);
        self.isolate(&mut command);
        command
    }

    async fn run(&self, args: &[&str]) -> Output {
        timeout(RUN_TIMEOUT, self.command(args).output())
            .await
            .expect("wing did not exit before the test timeout")
            .unwrap()
    }

    fn assert_requests(&self, expected: &[&str]) {
        assert_eq!(self.requests.lock().unwrap().as_slice(), expected);
    }
}

impl Drop for Stub {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.home);
    }
}

fn assert_unusable(output: Output, problems: bool, path: Option<&str>, context: &str) {
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert_eq!(output.status.code(), Some(78), "{context}: {stderr}");
    assert!(output.stdout.is_empty(), "{context}: {:?}", output.stdout);
    let problems = if problems {
        "  · providers: providers list cannot be empty\n"
    } else {
        ""
    };
    let edit = path.map_or_else(String::new, |path| format!(" / 编辑 {path}"));
    let expected = format!(
        "wing: 网关配置不可用，无法启动会话。\n{problems}\
         修复方式：运行 `wing` 打开设置面板，或 `wing config doctor`{edit}\n"
    );
    assert_eq!(stderr, expected, "{context}");
}

#[tokio::test]
async fn both_frontends_report_unusable_config_after_a_timely_path_lookup() {
    for (tag, get_reply, path) in [
        ("path-ok", GetReply::Success, Some(CONFIG_PATH)),
        ("path-timely", GetReply::Timely, Some(CONFIG_PATH)),
        ("path-500", GetReply::Error, None),
        ("path-bad-json", GetReply::BadJson, None),
    ] {
        for args in FRONTENDS {
            let stub = Stub::with_get(Mode::Unusable, get_reply, tag).await;
            assert_unusable(stub.run(args).await, true, path, &format!("{args:?} {tag}"));
            stub.assert_requests(&GET_REQUESTS);
        }
    }
}

async fn assert_slow_path_lookup_exits(args: &[&str], frontend: &str) {
    for (case, mode, reply, problems) in [
        ("no-headers", Mode::Unusable, GetReply::NoHeaders, true),
        ("partial", Mode::Unusable, GetReply::PartialBody, true),
        ("late", Mode::Unusable, GetReply::Late, true),
        ("late-body", Mode::Unusable, GetReply::LateBody, true),
        ("setup-mode", Mode::Setup503, GetReply::NoHeaders, false),
    ] {
        let tag = format!("{frontend}-{case}");
        let mut stub = Stub::with_get(mode, reply, &tag).await;
        let mut child = stub.command(args).spawn().unwrap();
        let mut stdout = child.stdout.take().unwrap();
        let mut stderr = child.stderr.take().unwrap();
        let mut stdout_bytes = Vec::new();
        let mut stderr_bytes = Vec::new();

        let Ok(Some(received)) = timeout(RUN_TIMEOUT, stub.get_seen.recv()).await else {
            child.kill().await.unwrap();
            panic!("{tag}: did not observe settings/get within startup timeout");
        };
        let result = timeout_at(received + EXIT_GRACE, async {
            tokio::try_join!(
                child.wait(),
                stdout.read_to_end(&mut stdout_bytes),
                stderr.read_to_end(&mut stderr_bytes),
            )
        })
        .await;
        let Ok(result) = result else {
            child.kill().await.unwrap();
            panic!("{tag}: did not exit within {EXIT_GRACE:?} of settings/get");
        };
        let (status, _, _) = result.unwrap();
        assert_unusable(
            Output {
                status,
                stdout: stdout_bytes,
                stderr: stderr_bytes,
            },
            problems,
            None,
            &tag,
        );
        stub.assert_requests(&GET_REQUESTS);
    }
}

#[tokio::test]
async fn stdio_exits_78_when_the_path_lookup_stalls() {
    assert_slow_path_lookup_exits(FRONTENDS[0], "stdio").await;
}

#[tokio::test]
async fn acp_exits_78_when_the_path_lookup_stalls() {
    assert_slow_path_lookup_exits(FRONTENDS[1], "acp").await;
}

#[tokio::test]
async fn status_errors_stop_both_frontends_without_a_path_lookup() {
    for (mode, status) in [(Mode::Status500, 500), (Mode::Status503, 503)] {
        for args in FRONTENDS {
            let stub = Stub::start(mode, "status-error").await;
            let output = stub.run(args).await;
            let stderr = String::from_utf8(output.stderr).unwrap();
            assert_eq!(output.status.code(), Some(1), "{args:?}: {stderr}");
            assert!(output.stdout.is_empty(), "{args:?}: {:?}", output.stdout);
            assert!(
                stderr.starts_with(&format!(
                    "wing error: gateway rejected the config preflight ({status}"
                )),
                "{args:?}: {stderr}"
            );
            assert!(stderr.contains("fixture status failure"), "{stderr}");
            assert!(!stderr.contains("网关配置不可用"), "{stderr}");
            stub.assert_requests(&["/api/health", "/api/settings/status"]);
        }
    }
}

#[tokio::test]
async fn invalid_api_key_stops_both_frontends_after_health() {
    let stub = Stub::start(Mode::Usable, "invalid-api-key").await;
    let tui_dir = stub.home.join("tui");
    std::fs::create_dir(&tui_dir).unwrap();
    std::fs::write(tui_dir.join("config.yaml"), "api_key: \"fixture\\nkey\"\n").unwrap();

    for (index, (args, message)) in FRONTENDS
        .into_iter()
        .zip([
            "Failed to create HTTP client",
            "failed to create HTTP client",
        ])
        .enumerate()
    {
        let output = stub.run(args).await;
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert_eq!(output.status.code(), Some(1), "{args:?}: {stderr}");
        assert!(output.stdout.is_empty(), "{args:?}: {:?}", output.stdout);
        assert!(
            stderr.starts_with(&format!(
                "wing error: {message}: invalid API key for HTTP header:"
            )),
            "{args:?}: {stderr}"
        );
        stub.assert_requests(&["/api/health", "/api/health"][..=index]);
    }
}

#[tokio::test]
async fn default_tui_reports_the_gateway_start_failure() {
    let stub = Stub::start(Mode::OtherService, "default-tui-other-service").await;
    let output = stub.run(&[]).await;
    let stderr = String::from_utf8(output.stderr).unwrap();

    assert_eq!(output.status.code(), Some(1), "{stderr}");
    assert!(output.stdout.is_empty(), "{:?}", output.stdout);
    assert!(
        stderr.starts_with(&format!(
            "wing error: Port {} is already in use by another process (not wing-gateway)",
            stub.port,
        )),
        "{stderr}"
    );
    // Discovery and startup share a single health check.
    stub.assert_requests(&["/api/health"]);
}

#[tokio::test]
async fn public_stdio_gateway_entry_discovers_running_gateway() {
    const PORT_ENV: &str = "WING_SETUP_PREFLIGHT_WRAPPER_PORT";
    if let Ok(port) = std::env::var(PORT_ENV) {
        let endpoint = wing::stdio::ensure_gateway_running().await.unwrap();
        assert_eq!(endpoint, ("127.0.0.1".into(), port.parse::<u16>().unwrap()));
        return;
    }

    // Re-exec this test so the library reads an isolated WING_HOME.
    let stub = Stub::start(Mode::Usable, "stdio-public-entry").await;
    let mut command = Command::new(std::env::current_exe().unwrap());
    stub.isolate(&mut command);
    command
        .args([
            "--exact",
            "public_stdio_gateway_entry_discovers_running_gateway",
        ])
        .env(PORT_ENV, stub.port.to_string())
        .kill_on_drop(true);
    let output = timeout(RUN_TIMEOUT, command.output())
        .await
        .expect("public gateway entry timed out")
        .unwrap();
    assert!(
        output.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    stub.assert_requests(&["/api/health"]);
}

#[tokio::test]
async fn usable_config_goes_down_the_normal_startup_chain() {
    for args in FRONTENDS {
        let stub = Stub::start(Mode::Usable, "usable").await;
        let output = stub.run(args).await;
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert_eq!(output.status.code(), Some(1), "{args:?}: {stderr}");
        assert!(output.stdout.is_empty(), "{args:?}: {:?}", output.stdout);
        assert!(!stderr.contains("网关配置不可用"), "{args:?}: {stderr}");
        assert!(stderr.contains("ws://"), "{args:?}: {stderr}");
        stub.assert_requests(&["/api/health", "/api/settings/status", "/ws"]);
    }
}
