//! Exercise `wing update` with a live loopback gateway that records every HTTP request.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use serde_json::{Value, json};
use tokio::net::TcpStream;

#[allow(dead_code)]
#[path = "common/e2e.rs"]
mod e2e;

use e2e::{
    RUN_TIMEOUT, read_request, request_path, send_json_with_status, start_fake_gateway,
    wing_command,
};

const HEALTH: &str = "GET /api/health";
const UPDATE: &str = "POST /api/session/update";
const RESUME: &str = "POST /api/session/resume";

type Request = (String, Option<Value>);

#[derive(Clone, Copy)]
enum UpdateResponse {
    Success,
    NotLoaded,
    MissingWorkspace,
}

struct GatewayState {
    response: UpdateResponse,
    requests: Mutex<Vec<Request>>,
}

async fn handle_connection(mut stream: TcpStream, state: Arc<GatewayState>) {
    let mut buffer = Vec::new();
    while let Some((head, body)) = read_request(&mut stream, &mut buffer).await {
        let method = head.split_whitespace().next().expect("HTTP method");
        let route = format!("{method} {}", request_path(&head));
        let body = (!body.is_empty()).then(|| serde_json::from_slice(&body).expect("request JSON"));
        let resumed = {
            let mut requests = state.requests.lock().unwrap();
            let resumed = requests.iter().any(|(route, _)| route == RESUME);
            requests.push((route.clone(), body));
            resumed
        };
        let (status, response) = match (route.as_str(), state.response) {
            (HEALTH, _) => (
                "200 OK",
                json!({"service": "wing-gateway", "status": "ok", "version": "test", "uptime": 1}),
            ),
            (RESUME, _) => (
                "200 OK",
                json!({"session_id": "s1", "workspace": "original"}),
            ),
            (UPDATE, UpdateResponse::NotLoaded) if !resumed => (
                "404 Not Found",
                json!({"error": "not_found", "detail": "session not found"}),
            ),
            (UPDATE, UpdateResponse::MissingWorkspace) => (
                "400 Bad Request",
                json!({"detail": "workspace directory does not exist"}),
            ),
            (UPDATE, _) => ("200 OK", json!({"ok": true})),
            _ => (
                "500 Internal Server Error",
                json!({"detail": "unexpected request"}),
            ),
        };
        if send_json_with_status(&mut stream, status, &response.to_string())
            .await
            .is_err()
        {
            break;
        }
    }
}

struct Gateway {
    home: PathBuf,
    state: Arc<GatewayState>,
}

impl Gateway {
    async fn start(tag: &str, response: UpdateResponse) -> Self {
        let state = Arc::new(GatewayState {
            response,
            requests: Mutex::new(Vec::new()),
        });
        let (home, _) = start_fake_gateway(
            "wing-update-workspace",
            tag,
            state.clone(),
            handle_connection,
        )
        .await;
        Self { home, state }
    }

    async fn run_update(&self, flags: &[&str], json_mode: bool) -> (i32, String, String) {
        let mut args = vec!["update", "s1"];
        args.extend_from_slice(flags);
        if json_mode {
            args.push("--json");
        }
        let mut command = wing_command(&args, &self.home);
        command
            .env_clear()
            .env("HOME", &self.home)
            .env("USERPROFILE", &self.home)
            .env("WING_HOME", &self.home)
            .env("WING_GATEWAY_CMD", self.home.join("disabled-gateway"))
            .current_dir(&self.home);
        #[cfg(windows)]
        if let Some(system_root) = std::env::var_os("SystemRoot") {
            command.env("SystemRoot", system_root);
        }
        let output = tokio::time::timeout(RUN_TIMEOUT, command.output())
            .await
            .unwrap_or_else(|_| panic!("wing {args:?} did not exit in {}s", RUN_TIMEOUT.as_secs()))
            .unwrap();
        (
            output.status.code().expect("wing exited normally"),
            String::from_utf8(output.stdout).unwrap(),
            String::from_utf8(output.stderr).unwrap(),
        )
    }

    fn assert_requests(&self, expected: &[(&str, Option<Value>)]) {
        let requests = self.state.requests.lock().unwrap();
        assert_eq!(requests.len(), expected.len(), "{requests:?}");
        for ((route, body), (expected_route, expected_body)) in requests.iter().zip(expected) {
            assert_eq!(route, expected_route, "{requests:?}");
            assert_eq!(body, expected_body, "{requests:?}");
        }
    }
}

impl Drop for Gateway {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.home);
    }
}

#[tokio::test]
async fn explicit_empty_workspace_rejects_the_entire_update_before_network_io() {
    let cases: [(&str, &[&str], UpdateResponse); 4] = [
        ("empty-value", &["--workspace", ""], UpdateResponse::Success),
        ("empty-equals", &["--workspace="], UpdateResponse::Success),
        (
            "empty-with-title",
            &["--title", "next", "--workspace", ""],
            UpdateResponse::Success,
        ),
        (
            "empty-with-title-404",
            &["--workspace=", "--title", "next"],
            UpdateResponse::NotLoaded,
        ),
    ];
    for (tag, flags, response) in cases {
        for json_mode in [false, true] {
            let gateway = Gateway::start(tag, response).await;
            let (code, stdout, stderr) = gateway.run_update(flags, json_mode).await;
            gateway.assert_requests(&[]);
            assert_eq!(code, 1, "{flags:?} json={json_mode}: {stderr}");
            assert!(stdout.is_empty(), "{stdout:?}");
            for fragment in ["--workspace cannot be empty", "omit it", "non-empty path"] {
                assert!(stderr.contains(fragment), "{stderr}");
            }
        }
    }
}

async fn assert_success(
    gateway: &Gateway,
    flags: &[&str],
    (field, value): (&str, Value),
    receipt_value: &str,
    json_mode: bool,
    recover_on_404: bool,
) {
    let request = (UPDATE, Some(json!({"session_id": "s1", (field): value})));
    let mut expected = vec![(HEALTH, None), request.clone()];
    if recover_on_404 {
        expected.extend([(RESUME, Some(json!({"session_id": "s1"}))), request]);
    }
    let (code, stdout, stderr) = gateway.run_update(flags, json_mode).await;
    assert_eq!(code, 0, "{flags:?} json={json_mode}: {stderr}");
    assert!(stderr.is_empty(), "{stderr}");
    gateway.assert_requests(&expected);
    if json_mode {
        assert_eq!(
            serde_json::from_str::<Value>(&stdout).unwrap(),
            json!({"ok": true, "session_id": "s1", "applied": [{"field": field, "value": receipt_value}]}),
        );
    } else {
        let label = format!("{field}:");
        assert_eq!(
            stdout,
            format!("session_id:  s1\n{label:<13} {receipt_value}\n")
        );
    }
}

#[tokio::test]
async fn omitted_workspace_and_explicit_empty_tools_keep_their_update_semantics() {
    for json_mode in [false, true] {
        let gateway = Gateway::start("title-only", UpdateResponse::Success).await;
        assert_success(
            &gateway,
            &["--title", "next"],
            ("title", json!("next")),
            "next",
            json_mode,
            false,
        )
        .await;

        let gateway = Gateway::start("clear-tools", UpdateResponse::Success).await;
        assert_success(
            &gateway,
            &["--tools", ""],
            ("tools", json!([])),
            "",
            json_mode,
            false,
        )
        .await;
    }
}

#[tokio::test]
async fn nonempty_workspaces_are_forwarded_verbatim_including_after_one_recovery() {
    for json_mode in [false, true] {
        let gateway = Gateway::start("absolute", UpdateResponse::Success).await;
        let absolute = gateway.home.join("目录 with spaces");
        let absolute = absolute.to_str().unwrap();
        assert_success(
            &gateway,
            &["--workspace", absolute],
            ("workspace", json!(absolute)),
            absolute,
            json_mode,
            false,
        )
        .await;
        for (tag, workspace) in [("space", " "), ("padded", " project "), ("dot", ".")] {
            let gateway = Gateway::start(tag, UpdateResponse::Success).await;
            assert_success(
                &gateway,
                &["--workspace", workspace],
                ("workspace", json!(workspace)),
                workspace,
                json_mode,
                false,
            )
            .await;
        }

        let gateway = Gateway::start("absolute-404", UpdateResponse::NotLoaded).await;
        let absolute = gateway.home.join("目录 with spaces");
        let absolute = absolute.to_str().unwrap();
        assert_success(
            &gateway,
            &["--workspace", absolute],
            ("workspace", json!(absolute)),
            absolute,
            json_mode,
            true,
        )
        .await;
    }
}

#[tokio::test]
async fn missing_workspace_reports_gateway_error_without_recovery() {
    for json_mode in [false, true] {
        let gateway = Gateway::start("missing-400", UpdateResponse::MissingWorkspace).await;
        let (code, stdout, stderr) = gateway
            .run_update(&["--workspace", "missing"], json_mode)
            .await;
        assert_eq!(code, 1, "{stderr}");
        assert!(stdout.is_empty(), "{stdout:?}");
        assert!(
            stderr.contains("400") && stderr.contains("workspace directory does not exist"),
            "{stderr}"
        );
        gateway.assert_requests(&[
            (HEALTH, None),
            (
                UPDATE,
                Some(json!({"session_id": "s1", "workspace": "missing"})),
            ),
        ]);
    }
}

#[tokio::test]
async fn update_without_fields_preserves_its_error_and_help_explains_workspace() {
    let gateway = Gateway::start("usage", UpdateResponse::Success).await;
    for json_mode in [false, true] {
        let (code, stdout, stderr) = gateway.run_update(&[], json_mode).await;
        assert_eq!(code, 1, "{stderr}");
        assert!(stdout.is_empty(), "{stdout:?}");
        assert!(stderr.contains("no update fields given"), "{stderr}");
    }
    let (code, stdout, stderr) = gateway.run_update(&["--help"], false).await;
    assert_eq!(code, 0, "{stderr}");
    assert!(stderr.is_empty(), "{stderr}");
    for fragment in [
        "--workspace",
        "non-empty",
        "Omit to keep the current workspace",
    ] {
        assert!(stdout.contains(fragment), "{stdout}");
    }
    gateway.assert_requests(&[]);
}
