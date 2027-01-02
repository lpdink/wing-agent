//! Run the real config CLI against a stateful loopback gateway.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::AsyncWriteExt;
use tokio::net::{TcpSocket, TcpStream};

#[allow(dead_code)]
#[path = "common/e2e.rs"]
mod e2e;

use e2e::{read_request, scratch_home, send_json_with_status, start_fake_gateway, wing_command};

const SCHEMA: &str = "GET /api/settings/schema";
const GET: &str = "GET /api/settings/get";
const SET: &str = "POST /api/settings/set";
const INITIAL: [&str; 3] = ["sentinel-removed/*.md", "b/*.md", "c/*.md"];
const REMAINING: [&str; 2] = ["b/*.md", "c/*.md"];
const NEW_VALUE: &str = "sentinel-input/*.md";
const REMOVE: &[&str] = &["remove", "config.commands.paths[00]"];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Reply {
    Disconnect { commit: bool },
    Malformed,
    TruncatedBody,
    HttpError(&'static str, &'static str),
    Rejected,
    Saved { reload_ok: bool },
}

struct State {
    calls: Vec<String>,
    writes: Vec<Value>,
    values: Value,
    fingerprint: u32,
    reply: Reply,
    disconnect_read: Option<&'static str>,
}

struct Gateway {
    home: PathBuf,
    state: Arc<Mutex<State>>,
}

impl Gateway {
    async fn start(reply: Reply, disconnect_read: Option<&'static str>) -> Self {
        let state = Arc::new(Mutex::new(State {
            calls: Vec::new(),
            writes: Vec::new(),
            values: json!({"commands": {"paths": INITIAL}}),
            fingerprint: 1,
            reply,
            disconnect_read,
        }));
        static NEXT_HOME: AtomicUsize = AtomicUsize::new(0);
        let tag = NEXT_HOME.fetch_add(1, Ordering::Relaxed).to_string();
        let (home, _) =
            start_fake_gateway("wing-config-receipt", &tag, state.clone(), handle).await;
        Self { home, state }
    }

    fn assert_calls(&self, expected: &[&str]) {
        assert_eq!(self.state.lock().unwrap().calls, expected);
    }

    fn assert_write(&self, paths: &Value) {
        let mut document = json!({"commands": {}});
        if !paths.is_null() {
            document["commands"]["paths"] = paths.clone();
        }
        let state = self.state.lock().unwrap();
        assert_eq!(state.writes, [json!({"base": "1", "document": document})]);
        assert_eq!(&state.values["commands"]["paths"], paths);
    }
}

impl Drop for Gateway {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.home);
    }
}

fn schema() -> Value {
    json!({
        "version": "fixture", "config_path": "/fixture/config.yaml", "groups": [],
        "root": {
            "key": "config", "path": "", "title": "Config", "doc": "", "kind": "object",
            "children": [{
                "key": "commands", "path": "commands", "title": "Commands", "doc": "", "kind": "object",
                "children": [{
                    "key": "paths", "path": "commands.paths", "title": "Paths", "doc": "", "kind": "list",
                    "element": {"key": "[]", "path": "commands.paths[]", "title": "Path", "doc": "", "kind": "str"}
                }]
            }]
        }
    })
}

async fn handle(mut stream: TcpStream, state: Arc<Mutex<State>>) {
    let mut buffer = Vec::new();
    loop {
        let Some((head, body)) = read_request(&mut stream, &mut buffer).await else {
            return;
        };
        let call = head
            .lines()
            .next()
            .unwrap()
            .strip_suffix(" HTTP/1.1")
            .unwrap();
        let response = {
            let mut state = state.lock().unwrap();
            state.calls.push(call.to_owned());
            if state.disconnect_read == Some(call) {
                return;
            }
            match call {
                SCHEMA => ("200 OK", schema().to_string()),
                GET => (
                    "200 OK",
                    json!({
                        "values": state.values, "fingerprint": state.fingerprint.to_string(),
                        "config_path": "/fixture/config.yaml"
                    })
                    .to_string(),
                ),
                SET => {
                    let request: Value = serde_json::from_slice(&body).unwrap();
                    let reply = state.reply;
                    if matches!(
                        reply,
                        Reply::Disconnect { commit: true }
                            | Reply::Malformed
                            | Reply::TruncatedBody
                            | Reply::Saved { .. }
                    ) || matches!(reply, Reply::HttpError("500 Internal Server Error", _))
                    {
                        state.values = request["document"].clone();
                        state.fingerprint += 1;
                    }
                    state.writes.push(request);
                    match reply {
                        Reply::Disconnect { .. } => return,
                        Reply::Malformed => ("200 OK", "{".to_owned()),
                        Reply::TruncatedBody => break,
                        Reply::HttpError(status, body) => (status, body.to_owned()),
                        Reply::Rejected => ("200 OK", json!({
                            "ok": false, "fingerprint": state.fingerprint.to_string(), "warnings": [],
                            "problems": [{"path": "commands.paths", "kind": "invalid_value", "message": "fixture validation"}]
                        }).to_string()),
                        Reply::Saved { reload_ok } => ("200 OK", json!({
                            "ok": true, "fingerprint": state.fingerprint.to_string(), "warnings": [],
                            "changed": ["commands.paths"], "reload": {
                                "ok": reload_ok,
                                "results": [{"name": "commands", "ok": reload_ok, "detail": "fixture reload"}]
                            }
                        }).to_string()),
                    }
                }
                _ => ("404 Not Found", "unexpected request".to_owned()),
            }
        };
        if send_json_with_status(&mut stream, response.0, &response.1)
            .await
            .is_err()
        {
            return;
        }
    }
    let _ = stream
        .write_all(
            b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 100\r\n\r\n{",
        )
        .await;
}

async fn config(home: &Path, args: &[&str], json: bool) -> (i32, String, String) {
    let mut full_args = vec!["config"];
    full_args.extend_from_slice(args);
    if json {
        full_args.push("--json");
    }
    let mut command = wing_command(&full_args, home);
    command
        .env_clear()
        .env("HOME", home)
        .env("WING_HOME", home)
        .current_dir(home);
    if let Some(profile) = std::env::var_os("LLVM_PROFILE_FILE") {
        command.env("LLVM_PROFILE_FILE", profile);
    }
    let output = tokio::time::timeout(Duration::from_secs(5), command.output())
        .await
        .unwrap_or_else(|_| panic!("wing {full_args:?} timed out"))
        .unwrap();
    (
        output.status.code().unwrap(),
        String::from_utf8(output.stdout).unwrap(),
        String::from_utf8(output.stderr).unwrap(),
    )
}

fn unknown_receipt(stderr: &str, lookup: &str) -> bool {
    stderr.contains("保存结果未知")
        && stderr.contains("可能已写入")
        && stderr.contains("核对")
        && stderr.contains(lookup)
        && !stderr.contains("未写盘")
        && !stderr.contains("wing start")
        && !stderr.contains("sentinel-")
        && !["新增项", "已移除", "已移动"]
            .iter()
            .any(|note| stderr.contains(note))
}

#[tokio::test]
async fn every_write_reports_an_unknown_receipt_in_both_output_modes() {
    let cases: &[(&[&str], Value)] = &[
        (REMOVE, json!(REMAINING)),
        (
            &["move", "commands.paths[0]", "1"],
            json!(["b/*.md", INITIAL[0], "c/*.md"]),
        ),
        (
            &["add", "commands.paths", NEW_VALUE],
            json!([INITIAL[0], "b/*.md", "c/*.md", NEW_VALUE]),
        ),
        (
            &["set", "commands.paths[0]", NEW_VALUE],
            json!([NEW_VALUE, "b/*.md", "c/*.md"]),
        ),
        (&["unset", "commands.paths"], Value::Null),
        (&["unset", "config.commands.paths[00]"], json!(REMAINING)),
    ];
    let mut failures = Vec::new();
    for json in [false, true] {
        for (args, expected) in cases {
            let gateway = Gateway::start(Reply::Disconnect { commit: true }, None).await;
            let (code, stdout, stderr) = config(&gateway.home, args, json).await;
            assert_eq!(code, 2, "{args:?}: {stderr}");
            assert!(stdout.is_empty(), "{args:?}: {stdout}");
            gateway.assert_calls(&[SCHEMA, GET, SET]);
            gateway.assert_write(expected);
            let checks_list = args[1] != "commands.paths" || args[0] == "add";
            if !unknown_receipt(&stderr, "wing config get commands.paths --json")
                || (checks_list && !stderr.contains("核对当前列表和下标"))
            {
                failures.push(format!("{args:?}, json={json}: {stderr}"));
            }
        }
    }
    assert!(
        failures.is_empty(),
        "{} cases:\n{}",
        failures.len(),
        failures.join("\n")
    );
}

#[tokio::test]
async fn remove_readback_distinguishes_committed_and_uncommitted_disconnects() {
    for (commit, expected) in [(false, json!(INITIAL)), (true, json!(REMAINING))] {
        let gateway = Gateway::start(Reply::Disconnect { commit }, None).await;
        let (code, stdout, stderr) = config(&gateway.home, REMOVE, false).await;
        assert_eq!(code, 2);
        assert!(stdout.is_empty());
        gateway.assert_calls(&[SCHEMA, GET, SET]);

        let (code, stdout, read_stderr) =
            config(&gateway.home, &["get", "commands.paths"], true).await;
        assert_eq!(code, 0, "{read_stderr}");
        assert!(read_stderr.is_empty(), "{read_stderr}");
        assert_eq!(
            serde_json::from_str::<Value>(&stdout).unwrap()["value"],
            expected
        );
        gateway.assert_calls(&[SCHEMA, GET, SET, SCHEMA, GET]);
        assert!(
            unknown_receipt(&stderr, "wing config get commands.paths --json"),
            "{stderr}"
        );
    }
}

#[tokio::test]
async fn malformed_and_ambiguous_http_receipts_keep_failure_codes() {
    for (reply, expected_code, detail, expected) in [
        (
            Reply::Malformed,
            2,
            "未收到可确认的保存回执",
            json!(REMAINING),
        ),
        (
            Reply::TruncatedBody,
            2,
            "未收到可确认的保存回执",
            json!(REMAINING),
        ),
        (
            Reply::HttpError("500 Internal Server Error", "fixture write error"),
            1,
            "API error (500): fixture write error",
            json!(REMAINING),
        ),
        (
            Reply::HttpError("408 Request Timeout", "fixture request timeout"),
            1,
            "API error (408): fixture request timeout",
            json!(INITIAL),
        ),
        (
            Reply::HttpError("504 Gateway Timeout", "fixture gateway timeout"),
            1,
            "API error (504): fixture gateway timeout",
            json!(INITIAL),
        ),
    ] {
        let gateway = Gateway::start(reply, None).await;
        let (code, stdout, stderr) = config(&gateway.home, REMOVE, true).await;
        assert_eq!(code, expected_code, "{reply:?}: {stderr}");
        assert!(stdout.is_empty(), "{stdout}");
        gateway.assert_calls(&[SCHEMA, GET, SET]);
        assert_eq!(
            gateway.state.lock().unwrap().values["commands"]["paths"],
            expected
        );
        assert!(
            unknown_receipt(&stderr, "wing config get commands.paths --json"),
            "{reply:?}: {stderr}"
        );
        assert!(stderr.contains(detail), "{stderr}");
    }
}

#[tokio::test]
async fn unknown_http_receipts_do_not_echo_setting_values() {
    for json in [false, true] {
        for (args, body, expected) in [
            (
                &["set", "commands.paths[0]", NEW_VALUE][..],
                r#"{"error":"write_failed","detail":"write error: sentinel-input/*.md"}"#,
                json!([NEW_VALUE, "b/*.md", "c/*.md"]),
            ),
            (
                &["add", "commands.paths", NEW_VALUE][..],
                "write error: sentinel-input/*.md",
                json!([INITIAL[0], "b/*.md", "c/*.md", NEW_VALUE]),
            ),
            (
                REMOVE,
                "write error: sentinel-removed/*.md",
                json!(REMAINING),
            ),
        ] {
            let reply = Reply::HttpError("500 Internal Server Error", body);
            let gateway = Gateway::start(reply, None).await;
            let (code, stdout, stderr) = config(&gateway.home, args, json).await;
            assert_eq!(code, 1, "{stderr}");
            assert!(stdout.is_empty(), "{stdout}");
            gateway.assert_calls(&[SCHEMA, GET, SET]);
            gateway.assert_write(&expected);
            assert!(
                unknown_receipt(&stderr, "wing config get commands.paths --json"),
                "{stderr}"
            );
            assert!(stderr.contains("500"), "{stderr}");
        }
    }
}

#[tokio::test]
async fn explicit_http_rejections_keep_their_diagnostics() {
    for (reply, code, message) in [
        (
            Reply::HttpError("409 Conflict", "fixture conflict"),
            3,
            "配置已被其它客户端修改",
        ),
        (
            Reply::HttpError("404 Not Found", "fixture absent endpoint"),
            1,
            "网关不提供该配置端点",
        ),
        (
            Reply::HttpError(
                "503 Service Unavailable",
                r#"{"error":"setup_mode","detail":"fixture setup"}"#,
            ),
            1,
            "网关处于修复模式",
        ),
    ] {
        let gateway = Gateway::start(reply, None).await;
        let (actual, stdout, stderr) = config(&gateway.home, REMOVE, false).await;
        assert_eq!(actual, code, "{stderr}");
        assert!(stdout.is_empty(), "{stdout}");
        assert!(
            stderr.contains(message) && stderr.contains("改动未写盘"),
            "{stderr}"
        );
        assert!(!stderr.contains("保存结果未知"), "{stderr}");
        gateway.assert_calls(&[SCHEMA, GET, SET]);
        assert_eq!(
            gateway.state.lock().unwrap().values["commands"]["paths"],
            json!(INITIAL)
        );
    }
}

#[tokio::test]
async fn decoded_save_receipts_keep_stdout_and_report_reload_failure_as_saved() {
    for json in [false, true] {
        for (reply, expected_code) in [
            (Reply::Rejected, 1),
            (Reply::Saved { reload_ok: true }, 0),
            (Reply::Saved { reload_ok: false }, 0),
        ] {
            let gateway = Gateway::start(reply, None).await;
            let (code, stdout, stderr) = config(&gateway.home, REMOVE, json).await;
            assert_eq!(code, expected_code, "{stderr}");
            assert!(stderr.is_empty(), "{stderr}");
            if json {
                let payload: Value = serde_json::from_str(&stdout).unwrap();
                assert_eq!(payload["ok"], code == 0);
                match reply {
                    Reply::Rejected => assert_eq!(
                        payload["response"]["problems"][0]["message"],
                        "fixture validation"
                    ),
                    Reply::Saved { reload_ok } => {
                        assert_eq!(payload["response"]["reload"]["ok"], reload_ok)
                    }
                    _ => unreachable!(),
                }
            } else {
                let message = match reply {
                    Reply::Rejected => "fixture validation",
                    Reply::Saved { reload_ok: true } => "已保存",
                    Reply::Saved { reload_ok: false } => "热重载未全部成功（配置已写盘且合法）",
                    _ => unreachable!(),
                };
                assert!(stdout.contains(message), "{stdout}");
            }
            assert!(!stdout.contains("保存结果未知"), "{stdout}");
            gateway.assert_calls(&[SCHEMA, GET, SET]);
        }
    }
}

#[tokio::test]
async fn failures_before_save_and_noops_never_post() {
    for (args, disconnect_read, code, message, calls) in [
        (
            &["remove", "commands.paths[]"][..],
            None,
            4,
            "模板路径",
            &[][..],
        ),
        (REMOVE, Some(SCHEMA), 2, "wing start", &[SCHEMA][..]),
        (REMOVE, Some(GET), 2, "wing start", &[SCHEMA, GET][..]),
        (
            &["move", "commands.paths[0]", "0"][..],
            None,
            0,
            "无操作",
            &[SCHEMA, GET][..],
        ),
    ] {
        let gateway = Gateway::start(Reply::Saved { reload_ok: true }, disconnect_read).await;
        let (actual, stdout, stderr) = config(&gateway.home, args, false).await;
        assert_eq!(actual, code, "{stderr}");
        let stream = if code == 0 { &stdout } else { &stderr };
        assert!(stream.contains(message), "{stream}");
        assert!(!stderr.contains("保存结果未知"), "{stderr}");
        gateway.assert_calls(calls);
    }

    let socket = TcpSocket::new_v4().unwrap();
    socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let port = socket.local_addr().unwrap().port();
    let home = scratch_home("wing-config-receipt", "not-listening");
    std::fs::write(
        home.join("core/config.yaml"),
        format!("gateway:\n  host: 127.0.0.1\n  port: {port}\n"),
    )
    .unwrap();
    let (code, stdout, stderr) = config(&home, REMOVE, false).await;
    std::fs::remove_dir_all(home).unwrap();
    assert_eq!(code, 2);
    assert!(stdout.is_empty());
    assert!(
        stderr.contains("wing start") && !stderr.contains("保存结果未知"),
        "{stderr}"
    );
}
