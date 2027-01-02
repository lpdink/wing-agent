//! Exercise the CLI request and receipt boundaries using a loopback stub.

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use serde_json::{Value, json};
use tokio::io::AsyncWriteExt;
use tokio::net::TcpStream;

mod common;

use common::e2e::{
    RUN_TIMEOUT, read_request, send_json_with_status, start_fake_gateway, wing_command,
};

const SCHEMA: &str = "GET /api/settings/schema";
const GET: &str = "GET /api/settings/get";
const SET: &str = "POST /api/settings/set";
const READS: &[&str] = &[SCHEMA, GET];
const SAVE: &[&str] = &[SCHEMA, GET, SET];
const BATCH: &[&str] = &[
    "--set",
    "config.providers[00].models[0].id",
    " new,=id ",
    "--set",
    "agents[0].model",
    "new,=id",
    "--set",
    "images.max_bytes",
    "2000",
];
const PATHS: &[&str] = &[
    "providers[0].models[0].id",
    "agents[0].model",
    "images.max_bytes",
];

#[derive(Clone)]
enum Reply {
    Disconnect,
    Redirect(u16),
    Http(&'static str, Value),
    Raw(&'static str),
}

struct State {
    schema: Value,
    snapshot: Value,
    read_override: Option<(&'static str, Reply)>,
    reply: Reply,
    connections: AtomicUsize,
    requests: Mutex<Vec<(String, usize)>>,
    posts: Mutex<Vec<Value>>,
}

fn node(key: &str, kind: &str, children: Vec<Value>) -> Value {
    json!({"key": key, "path": key, "title": key, "doc": "", "kind": kind, "children": children})
}

fn fixture(reply: Reply) -> State {
    let mut model_id = node("id", "str", vec![]);
    model_id["nullable"] = json!(true);
    let mut models = node("models", "list", vec![]);
    models["element"] = node("[]", "object", vec![model_id]);
    let mut providers = node("providers", "list", vec![]);
    providers["element"] = node("[]", "object", vec![models]);
    let mut agents = node("agents", "list", vec![]);
    agents["element"] = node("[]", "object", vec![node("model", "str", vec![])]);
    let images = node("images", "object", vec![node("max_bytes", "int", vec![])]);
    State {
        schema: json!({
            "version": "test", "config_path": "test.yaml", "groups": [],
            "root": node("config", "object", vec![providers, agents, images]),
        }),
        snapshot: json!({
            "values": {
                "providers": [{"name": "synth", "api_key": null, "models": [{"name": "wire", "id": "old"}]}],
                "agents": [{"name": "example", "model": "old"}],
                "images": {"max_bytes": 500, "keep_last_n": 1},
            },
            "fingerprint": "original", "config_path": "test.yaml",
        }),
        read_override: None,
        reply,
        connections: AtomicUsize::new(0),
        requests: Mutex::new(Vec::new()),
        posts: Mutex::new(Vec::new()),
    }
}

fn successful_receipt() -> Value {
    json!({
        "ok": true, "fingerprint": "saved", "warnings": ["fixture warning"],
        "changed": PATHS, "restart_required": ["fixture.restart"], "setup_mode_exited": true,
        "reload": {"ok": false, "results": [{"name": "fixture", "ok": false, "detail": "reload failed"}]},
    })
}

struct Gateway {
    home: PathBuf,
    state: Arc<State>,
}

impl Gateway {
    async fn start(tag: &str, state: State) -> Self {
        let state = Arc::new(state);
        let (home, _) = start_fake_gateway("wing-set-many", tag, state.clone(), handle_conn).await;
        Self { home, state }
    }

    async fn run(&self, args: &[&str], json_mode: bool) -> (i32, String, String) {
        let mut cli_args = vec!["config", "set-many"];
        cli_args.extend(args);
        if json_mode {
            cli_args.push("--json");
        }
        let mut command = wing_command(&cli_args, &self.home);
        command
            .env_clear()
            .env("HOME", &self.home)
            .env("WING_HOME", &self.home)
            .current_dir(&self.home);
        if let Some(profile) = std::env::var_os("LLVM_PROFILE_FILE") {
            command.env("LLVM_PROFILE_FILE", profile);
        }
        let child = command.spawn().unwrap();
        let output = tokio::time::timeout(RUN_TIMEOUT, child.wait_with_output())
            .await
            .expect("config command timed out")
            .unwrap();
        (
            output.status.code().expect("config command exited"),
            String::from_utf8(output.stdout).unwrap(),
            String::from_utf8(output.stderr).unwrap(),
        )
    }

    fn assert_requests(&self, expected: &[&str]) {
        let requests = self.state.requests.lock().unwrap();
        let lines: Vec<_> = requests.iter().map(|(line, _)| line.as_str()).collect();
        assert_eq!(lines, expected);
        let connections: HashSet<_> = requests.iter().map(|(_, connection)| *connection).collect();
        assert_eq!(
            connections.len(),
            expected.len(),
            "batch reused an HTTP connection"
        );
        assert_eq!(
            self.state.posts.lock().unwrap().len(),
            expected.iter().filter(|&&req| req == SET).count()
        );
    }
}

impl Drop for Gateway {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.home);
    }
}

async fn handle_conn(mut stream: TcpStream, state: Arc<State>) {
    let connection = state.connections.fetch_add(1, Ordering::Relaxed);
    let mut buffer = Vec::new();
    while let Some((head, body)) = read_request(&mut stream, &mut buffer).await {
        let mut request_line = head.split_whitespace();
        let method = request_line.next().unwrap();
        let path = request_line.next().unwrap();
        let request = format!("{method} {path}");
        state
            .requests
            .lock()
            .unwrap()
            .push((request.clone(), connection));
        let reply = match request.as_str() {
            line if state
                .read_override
                .as_ref()
                .is_some_and(|(target, _)| *target == line) =>
            {
                state.read_override.as_ref().unwrap().1.clone()
            }
            SCHEMA => Reply::Http("200 OK", state.schema.clone()),
            GET => Reply::Http("200 OK", state.snapshot.clone()),
            SET => {
                state
                    .posts
                    .lock()
                    .unwrap()
                    .push(serde_json::from_slice(&body).unwrap());
                state.reply.clone()
            }
            _ => Reply::Http("404 Not Found", json!({})),
        };
        let result = match reply {
            Reply::Disconnect => return,
            Reply::Redirect(status) => {
                let headers = format!(
                    "HTTP/1.1 {status} Redirect\r\nLocation: /sink\r\nContent-Length: 0\r\n\r\n"
                );
                stream.write_all(headers.as_bytes()).await
            }
            Reply::Http(status, body) => {
                send_json_with_status(&mut stream, status, &body.to_string()).await
            }
            Reply::Raw(body) => send_json_with_status(&mut stream, "200 OK", body).await,
        };
        if result.is_err() {
            return;
        }
    }
}

fn assert_unknown(stderr: &str, paths: &[&str]) {
    assert!(
        stderr.contains("结果未知") && stderr.contains("可能已写入"),
        "{stderr}"
    );
    assert!(
        stderr.contains(&format!("全部 {} 项", paths.len())),
        "{stderr}"
    );
    assert!(stderr.contains("wing config list --json"), "{stderr}");
    assert!(
        stderr.contains("overridden") && stderr.contains("problems"),
        "{stderr}"
    );
    let listed: Vec<_> = stderr
        .lines()
        .filter_map(|line| line.strip_prefix("  · "))
        .collect();
    assert_eq!(listed, paths);
    assert!(!stderr.contains("new,=id") && !stderr.contains("fixture body"));
}

#[tokio::test]
async fn sends_one_snapshot_and_keeps_the_saved_receipt_and_reload_warning() {
    for json_mode in [false, true] {
        let receipt = successful_receipt();
        let mut state = fixture(Reply::Http("200 OK", receipt.clone()));
        state.snapshot["values"]["providers"][0]["extra_body"] =
            json!({"numbers": [u64::MAX, i64::MIN, 0.125]});
        let gateway = Gateway::start(&format!("save-{json_mode}"), state).await;
        let (code, stdout, stderr) = gateway.run(BATCH, json_mode).await;
        assert_eq!((code, stderr.as_str()), (0, ""));
        gateway.assert_requests(SAVE);
        let mut expected = gateway.state.snapshot["values"].clone();
        expected["providers"][0]["models"][0]["id"] = json!("new,=id");
        expected["agents"][0]["model"] = json!("new,=id");
        expected["images"]["max_bytes"] = json!(2000);
        assert_eq!(
            *gateway.state.posts.lock().unwrap(),
            vec![json!({"base": "original", "document": expected})]
        );
        if json_mode {
            let output: Value = serde_json::from_str(&stdout).unwrap();
            assert_eq!(output["ok"], true);
            assert!(output["note"].is_null() && output["noop"].is_null());
            for key in [
                "warnings",
                "restart_required",
                "reload",
                "setup_mode_exited",
            ] {
                assert_eq!(output["response"][key], receipt[key]);
            }
        } else {
            for notice in [
                "已保存",
                "fixture warning",
                "fixture.restart",
                "热重载未全部成功",
                "reload failed",
                "已转入正常模式",
            ] {
                assert!(stdout.contains(notice), "{stdout}");
            }
        }
    }
}

#[tokio::test]
async fn rejects_invalid_batches_without_a_save() {
    let offline: &[(&[&str], i32)] = &[
        (&[], 2),
        (&["--set", "images.max_bytes"], 2),
        (
            &[
                "--set",
                "images.max_bytes",
                "2000",
                "--set",
                "agents[].model",
                "x",
            ],
            4,
        ),
        (
            &[
                "--set",
                "images.max_bytes",
                "2000",
                "--set",
                "agents[.",
                "x",
            ],
            4,
        ),
        (&["--set", "images.max_bytes", "2000", "--force"], 2),
        (
            &["--set", "images.max_bytes", "2000", "--json-value", "{}"],
            2,
        ),
    ];
    for (index, (args, expected)) in offline.iter().enumerate() {
        let gateway = Gateway::start(&format!("offline-{index}"), fixture(Reply::Disconnect)).await;
        let (code, stdout, stderr) = gateway.run(args, true).await;
        assert_eq!((code, stdout.as_str()), (*expected, ""), "{stderr}");
        gateway.assert_requests(&[]);
    }
    let invalid = [
        ("agents[3].model", "x"),
        ("providers[0].models[3].id", "x"),
        ("images.max_bytes", "bad-int"),
        ("agents[0]", "{}"),
        ("providers[0].name", "synth"),
        (r#"agents["0"].model"#, "x"),
        ("config.config.images.max_bytes", "2000"),
    ];
    for (index, (path, value)) in invalid.iter().enumerate() {
        let gateway = Gateway::start(&format!("invalid-{index}"), fixture(Reply::Disconnect)).await;
        let (code, stdout, stderr) = gateway
            .run(
                &["--set", "agents[0].model", "x", "--set", path, value],
                true,
            )
            .await;
        assert_eq!((code, stdout.as_str()), (4, ""), "{stderr}");
        assert!(stderr.contains("第 2 项"), "{stderr}");
        gateway.assert_requests(READS);
    }
}

#[tokio::test]
async fn rejects_duplicate_paths_after_normalizing_root_and_index() {
    let gateway = Gateway::start("duplicate-paths", fixture(Reply::Disconnect)).await;
    let (code, stdout, stderr) = gateway
        .run(
            &[
                "--set",
                "agents[0].model",
                "new",
                "--set",
                "config.agents[00].model",
                "other",
            ],
            true,
        )
        .await;
    assert_eq!((code, stdout.as_str()), (4, ""), "{stderr}");
    assert!(
        stderr.contains("第 2 项 `agents[0].model`") && stderr.contains("与第 1 项重复"),
        "{stderr}"
    );
    gateway.assert_requests(READS);
}

#[tokio::test]
async fn rejects_document_and_catalog_drift_without_a_save() {
    for (index, (property, value)) in [
        ("kind", json!("str")),
        ("editable", json!(false)),
        ("secret", json!(true)),
        ("apply", json!("readonly")),
    ]
    .into_iter()
    .enumerate()
    {
        let mut state = fixture(Reply::Disconnect);
        state.schema["root"]["children"][2]["children"][0][property] = value;
        let gateway = Gateway::start(&format!("catalog-{index}"), state).await;
        let (code, _, stderr) = gateway.run(BATCH, false).await;
        assert_eq!(code, 4, "{stderr}");
        assert!(stderr.contains("第 3 项"));
        gateway.assert_requests(READS);
    }
    let mut state = fixture(Reply::Disconnect);
    state.snapshot["problems"] = json!([{"kind": "invalid_yaml", "message": "test"}]);
    let gateway = Gateway::start("invalid-document", state).await;
    let (code, _, stderr) = gateway.run(BATCH, true).await;
    assert_eq!(code, 4);
    assert!(stderr.contains("wing config doctor"));
    gateway.assert_requests(READS);
    let mut state = fixture(Reply::Disconnect);
    state.read_override = Some((SCHEMA, Reply::Http("503 Service Unavailable", json!({}))));
    let gateway = Gateway::start("unavailable-schema", state).await;
    let (code, stdout, stderr) = gateway.run(BATCH, true).await;
    assert_eq!((code, stdout.as_str()), (1, ""));
    assert!(!stderr.contains("可能已写入"));
    gateway.assert_requests(&[SCHEMA]);
}

#[tokio::test]
async fn redirects_and_uncertain_receipts_never_repeat_the_request() {
    let cases = [
        (
            Reply::Raw(r#"[true,"saved",[],[],[],null,false,null,[]]"#),
            1,
        ),
        (Reply::Disconnect, 2),
        (Reply::Redirect(307), 1),
        (Reply::Redirect(308), 1),
        (Reply::Http("202 Accepted", successful_receipt()), 1),
        (
            Reply::Http(
                "503 Service Unavailable",
                json!({"detail": "fixture body new,=id"}),
            ),
            1,
        ),
        (Reply::Raw("{"), 1),
    ];
    for (index, (reply, expected)) in cases.into_iter().enumerate() {
        for json_mode in [false, true] {
            let gateway = Gateway::start(
                &format!("unknown-{index}-{json_mode}"),
                fixture(reply.clone()),
            )
            .await;
            let (code, stdout, stderr) = gateway.run(BATCH, json_mode).await;
            assert_eq!((code, stdout.as_str()), (expected, ""), "{stderr}");
            assert_unknown(&stderr, PATHS);
            gateway.assert_requests(SAVE);
        }
    }
}

#[tokio::test]
async fn read_redirects_stop_before_saving() {
    for (target, requests) in [(SCHEMA, &READS[..1]), (GET, READS)] {
        for status in [307, 308] {
            let mut state = fixture(Reply::Disconnect);
            state.read_override = Some((target, Reply::Redirect(status)));
            let gateway = Gateway::start(
                &format!("read-redirect-{target}-{status}").replace('/', "-"),
                state,
            )
            .await;
            let (code, stdout, stderr) = gateway.run(BATCH, true).await;
            assert_eq!((code, stdout.as_str()), (1, ""), "{stderr}");
            assert!(
                stderr.contains(&status.to_string()) && !stderr.contains("可能已写入"),
                "{stderr}"
            );
            gateway.assert_requests(requests);
        }
    }
}

#[tokio::test]
async fn refuses_a_snapshot_that_would_lose_an_unselected_number() {
    let mut state = fixture(Reply::Http("200 OK", successful_receipt()));
    state.read_override = Some((
        GET,
        Reply::Raw(
            r#"{
        "values": {"images": {"max_bytes": 500}, "providers": [{"extra_body": {"wide": [18446744073709551617]}}]},
        "fingerprint": "original", "config_path": "test.yaml"
    }"#,
        ),
    ));
    let gateway = Gateway::start("lossy-snapshot", state).await;
    let (code, stdout, stderr) = gateway
        .run(&["--set", "images.max_bytes", "2000"], true)
        .await;
    assert_eq!((code, stdout.as_str()), (1, ""), "{stderr}");
    assert!(
        stderr.contains("cannot be represented exactly")
            && stderr.contains("/providers/0/extra_body/wide/0")
            && !stderr.contains("18446744073709551617"),
        "{stderr}"
    );
    assert!(!stderr.contains("可能已写入"), "{stderr}");
    gateway.assert_requests(READS);
}

#[tokio::test]
async fn a_business_refusal_is_reported_on_stdout() {
    let response = json!({"ok": false, "fingerprint": "original", "warnings": [], "problems": [{
        "path": "agents[0].model", "kind": "unknown_reference", "message": "unknown ID", "hint": "set every reference",
    }]});
    for json_mode in [false, true] {
        let gateway = Gateway::start(
            &format!("business-refusal-{json_mode}"),
            fixture(Reply::Http("200 OK", response.clone())),
        )
        .await;
        let (code, stdout, stderr) = gateway.run(&BATCH[..3], json_mode).await;
        assert_eq!((code, stderr.as_str()), (1, ""));
        gateway.assert_requests(SAVE);
        if json_mode {
            let output: Value = serde_json::from_str(&stdout).unwrap();
            assert_eq!(output["ok"], false);
            assert_eq!(output["response"]["problems"], response["problems"]);
        } else {
            for notice in [
                "未写盘",
                "agents[0].model",
                "unknown ID",
                "set every reference",
            ] {
                assert!(stdout.contains(notice), "{stdout}");
            }
        }
    }
}

#[tokio::test]
async fn explicit_refusal_preserves_exit_category_and_output_stream() {
    for (tag, status, body, expected) in [
        ("conflict", "409 Conflict", json!({}), 3),
        ("bad-request", "400 Bad Request", json!({}), 1),
        ("unauthenticated", "401 Unauthorized", json!({}), 1),
        ("forbidden", "403 Forbidden", json!({}), 1),
        ("missing", "404 Not Found", json!({}), 1),
        ("method", "405 Method Not Allowed", json!({}), 1),
        ("bad-payload", "422 Unprocessable Entity", json!({}), 1),
        (
            "setup",
            "503 Service Unavailable",
            json!({"error":"setup_mode"}),
            1,
        ),
    ] {
        let gateway = Gateway::start(tag, fixture(Reply::Http(status, body))).await;
        let (code, stdout, stderr) = gateway.run(BATCH, true).await;
        assert_eq!((code, stdout.as_str()), (expected, ""), "{stderr}");
        assert!(
            !stderr.is_empty() && !stderr.contains("结果未知"),
            "{stderr}"
        );
        if expected == 3 {
            assert!(
                stderr.contains("未覆盖") && stderr.contains("下标") && !stderr.contains("--force"),
                "{stderr}"
            );
        }
        gateway.assert_requests(SAVE);
    }
}

#[tokio::test]
async fn unknown_receipt_includes_all_ten_agent_paths_in_input_order() {
    let mut state = fixture(Reply::Disconnect);
    state.snapshot["values"]["agents"] = json!(vec![json!({"model": "old"}); 10]);
    let gateway = Gateway::start("ten-agents", state).await;
    let paths: Vec<_> = (0..10)
        .rev()
        .map(|index| format!("agents[{index}].model"))
        .collect();
    let paths: Vec<_> = paths.iter().map(String::as_str).collect();
    let args: Vec<_> = paths
        .iter()
        .flat_map(|&path| ["--set", path, "new,=id"])
        .collect();
    let (code, stdout, stderr) = gateway.run(&args, false).await;
    assert_eq!((code, stdout.as_str()), (2, ""));
    assert_unknown(&stderr, &paths);
    gateway.assert_requests(SAVE);
}
