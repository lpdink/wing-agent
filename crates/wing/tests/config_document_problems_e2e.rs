//! Exercise config reads through the real binary and a loopback settings stub.

use std::fs;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};
use tokio::net::TcpStream;

#[allow(dead_code)]
#[path = "common/e2e.rs"]
mod e2e;

use e2e::{read_request, send_json_with_status, start_fake_gateway, wing_command};

const SCHEMA_REQUEST: &str = "GET /api/settings/schema";
const GET_REQUEST: &str = "GET /api/settings/get";
const CONFIG_PATH: &str = "/synthetic/core/config.yaml";
const DOCUMENT_MESSAGE: &str = "synthetic document message";
const DOCUMENT_HINT: &str = "synthetic document hint";
const FIELD_MESSAGE: &str = "synthetic field message";

struct SettingsStub {
    schema: String,
    current: String,
    fail_request: Option<&'static str>,
    requests: Mutex<Vec<String>>,
}

async fn handle_connection(mut stream: TcpStream, state: Arc<SettingsStub>) {
    let mut buffer = Vec::new();
    while let Some((head, _)) = read_request(&mut stream, &mut buffer).await {
        let request = head.lines().next().unwrap_or_default();
        let request = request
            .rsplit_once(' ')
            .map_or(request, |(request, _)| request);
        state.requests.lock().unwrap().push(request.to_owned());
        let (status, body) = match request {
            request if state.fail_request == Some(request) => ("503 Service Unavailable", "{}"),
            SCHEMA_REQUEST => ("200 OK", state.schema.as_str()),
            GET_REQUEST => ("200 OK", state.current.as_str()),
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

struct ConfigCli {
    home: PathBuf,
    stub: Arc<SettingsStub>,
}

impl ConfigCli {
    async fn start(
        tag: &str,
        values: Value,
        problems: Value,
        fail_request: Option<&'static str>,
    ) -> Self {
        let schema = json!({
            "version": "synthetic", "config_path": CONFIG_PATH, "groups": [],
            "root": {"key": "config", "path": "", "kind": "object", "title": "Config", "doc": "",
                "children": [
                    {"key": "images", "path": "images", "kind": "object", "title": "Images", "doc": "",
                        "section": "Images", "children": [
                            {"key": "max_bytes", "path": "images.max_bytes", "kind": "int",
                                "title": "Maximum image size", "doc": "Maximum image size",
                                "has_default": true, "default": 4718592}
                        ]}
                ]}
        });
        let current = json!({
            "values": values, "problems": problems, "fingerprint": "synthetic",
            "config_path": CONFIG_PATH, "secrets": {}, "setup_mode": false,
        });
        let stub = Arc::new(SettingsStub {
            schema: schema.to_string(),
            current: current.to_string(),
            fail_request,
            requests: Mutex::new(Vec::new()),
        });
        let (home, _) = start_fake_gateway(
            "wing-config-document-problems",
            tag,
            stub.clone(),
            handle_connection,
        )
        .await;
        Self { home, stub }
    }

    async fn run(&self, args: &[&str], code: i32, requests: &[&str]) -> (String, String) {
        let mut command = wing_command(args, &self.home);
        command
            .env_clear()
            .env("HOME", &self.home)
            .env("WING_HOME", &self.home)
            .env("TERM", "dumb")
            .env("NO_COLOR", "1")
            .env("WING_GATEWAY_CMD", self.home.join("no-gateway-launcher"))
            .current_dir(&self.home);
        let output = tokio::time::timeout(Duration::from_secs(3), command.output())
            .await
            .expect("config query timed out")
            .expect("run wing config");
        let stdout = String::from_utf8(output.stdout).unwrap();
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert_eq!(output.status.code(), Some(code), "{args:?}: {stderr}");
        assert_eq!(
            std::mem::take(&mut *self.stub.requests.lock().unwrap()),
            requests,
            "{args:?}"
        );
        (stdout, stderr)
    }

    async fn query(&self, args: &[&str]) -> String {
        let (stdout, stderr) = self.run(args, 0, &[SCHEMA_REQUEST, GET_REQUEST]).await;
        assert!(stderr.is_empty(), "{args:?}: {stderr}");
        stdout
    }
}

impl Drop for ConfigCli {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.home);
    }
}

fn assert_notice(stdout: &str, count: usize) -> &str {
    let (notice, body) = stdout
        .split_once('\n')
        .expect("notice line and query output");
    assert!(
        notice.contains(&format!("{count} 个文档级问题")),
        "{stdout}"
    );
    assert!(notice.contains("wing config doctor"), "{stdout}");
    assert!(!body.contains("个文档级问题"), "{stdout}");
    assert!(!stdout.contains(DOCUMENT_MESSAGE), "{stdout}");
    assert!(!stdout.contains(DOCUMENT_HINT), "{stdout}");
    body
}

#[tokio::test]
async fn default_and_empty_list_keep_document_problem_notice() {
    let problems = json!([{"path": null, "kind": "invalid_value",
        "message": DOCUMENT_MESSAGE, "hint": DOCUMENT_HINT}]);
    let current = ConfigCli::start("document", json!({}), problems.clone(), None).await;
    let control = ConfigCli::start("clean", json!({}), json!([]), None).await;
    for args in [
        &["config", "get", "images.max_bytes"][..],
        &["config", "list", "--section", "Images"],
        &["config", "list", "--section", "Images", "--only-overridden"],
    ] {
        let stdout = current.query(args).await;
        let body = assert_notice(&stdout, 1);
        assert_eq!(body, control.query(args).await);
        if args.contains(&"--only-overridden") {
            assert_eq!(body, "（没有匹配的设置项）\n");
        }
    }
    let args = ["config", "get", "images.max_bytes", "--json"];
    let mut output: Value = serde_json::from_str(&current.query(&args).await).unwrap();
    let clean: Value = serde_json::from_str(&control.query(&args).await).unwrap();
    assert_eq!(
        output
            .as_object_mut()
            .unwrap()
            .remove("document_problem_count"),
        Some(json!(1))
    );
    assert_eq!(output, clean);
    assert_eq!(output["value"], 4718592);
    assert_eq!(output["overridden"], false);
    assert!(output["problem"].is_null());

    let args = [
        "config",
        "list",
        "--json",
        "--section",
        "Images",
        "--only-overridden",
    ];
    let output: Value = serde_json::from_str(&current.query(&args).await).unwrap();
    assert_eq!(output["problems"], problems);
    assert_eq!(output["rows"], json!([]));
    assert!(output.get("document_problem_count").is_none());
}

#[tokio::test]
async fn missing_and_null_paths_count_without_replacing_field_diagnostics() {
    let field = json!({"path": "images.max_bytes", "kind": "invalid_value",
        "message": FIELD_MESSAGE, "hint": null});
    let null_path = json!({"path": null, "kind": "invalid_value", "message": DOCUMENT_MESSAGE,
        "hint": DOCUMENT_HINT});
    let missing_path = json!({"kind": "future", "message": DOCUMENT_MESSAGE});
    let values = json!({"images": {"max_bytes": -2}});
    let control = ConfigCli::start("field", values.clone(), json!([field]), None).await;
    let current = ConfigCli::start(
        "mixed",
        values,
        json!([field, null_path, missing_path]),
        None,
    )
    .await;
    let args = ["config", "get", "config.images.max_bytes"];
    let stdout = current.query(&args).await;
    let body = assert_notice(&stdout, 2);
    assert_eq!(body, control.query(&args).await);
    assert!(body.contains(FIELD_MESSAGE));

    let args = ["config", "get", "config.images.max_bytes", "--json"];
    let stdout = current.query(&args).await;
    assert!(!stdout.contains(DOCUMENT_MESSAGE));
    assert!(!stdout.contains(DOCUMENT_HINT));
    let mut output: Value = serde_json::from_str(&stdout).unwrap();
    let control: Value = serde_json::from_str(&control.query(&args).await).unwrap();
    assert!(control.get("document_problem_count").is_none());
    assert_eq!(
        output
            .as_object_mut()
            .unwrap()
            .remove("document_problem_count"),
        Some(json!(2))
    );
    assert_eq!(output, control);
    assert_eq!(output["problem"], field);
    assert_eq!(output["path"], "images.max_bytes");
    assert_eq!(output["value"], -2);
    assert_eq!(output["overridden"], true);
}

#[tokio::test]
async fn usage_and_http_failures_still_use_stderr() {
    let problems = json!([{"kind": "future", "message": DOCUMENT_MESSAGE}]);
    let current = ConfigCli::start("usage", json!({}), problems, None).await;
    for (args, message) in [
        (&["config", "get", "images..max_bytes"][..], "路径文法非法"),
        (&["config", "list", "--section", "Unknown"], "未知分组"),
    ] {
        let (stdout, stderr) = current.run(args, 4, &[SCHEMA_REQUEST, GET_REQUEST]).await;
        assert!(stdout.is_empty(), "{stdout}");
        assert!(stderr.contains(message), "{stderr}");
    }
    for (tag, failure, requests, message) in [
        (
            "schema-503",
            SCHEMA_REQUEST,
            &[SCHEMA_REQUEST][..],
            "读取设置目录失败",
        ),
        (
            "get-503",
            GET_REQUEST,
            &[SCHEMA_REQUEST, GET_REQUEST][..],
            "读取配置失败",
        ),
    ] {
        let current = ConfigCli::start(tag, json!({}), json!([]), Some(failure)).await;
        let (stdout, stderr) = current
            .run(&["config", "get", "images.max_bytes"], 1, requests)
            .await;
        assert!(stdout.is_empty(), "{stdout}");
        assert!(stderr.contains(message), "{stderr}");
    }
}
