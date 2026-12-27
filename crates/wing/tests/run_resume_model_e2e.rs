#![allow(clippy::unwrap_used, reason = "test assertions and fixture setup")]

#[path = "common/e2e.rs"]
#[allow(dead_code)]
mod e2e;

use std::path::{Path, PathBuf};
use std::process::{Output, Stdio};
use std::sync::{Arc, Mutex};

use serde_json::{Value, json};

const IGNORED: &str = "--model is ignored on resume";
const ACCEPTED: &str = "prompt was accepted, but session details are unavailable";

#[derive(Debug, PartialEq)]
struct Request {
    method: String,
    target: String,
    body: Value,
}

struct TestHome(PathBuf);

impl Drop for TestHome {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[derive(Clone, Copy)]
enum Reply {
    Model(Option<&'static str>),
    InfoUnavailable,
    ResumeFailed,
    SendFailed,
}

impl Reply {
    fn respond(self, method: &str, target: &str) -> (&'static str, Value) {
        let unavailable = || {
            (
                "503 Service Unavailable",
                json!({"detail": "fixture unavailable"}),
            )
        };
        match (method, target) {
            ("POST", "/api/session/resume") if matches!(self, Self::ResumeFailed) => unavailable(),
            ("POST", "/api/session/resume" | "/api/session/create") => (
                "200 OK",
                json!({"session_id": "s1", "template_name": "default", "workspace": null, "backend": "memory"}),
            ),
            ("POST", "/api/session/send") if matches!(self, Self::SendFailed) => unavailable(),
            ("POST", "/api/session/send") => ("200 OK", json!({"ok": true, "request_id": "req-1"})),
            ("GET", "/api/session/info?session_id=s1") => match self {
                Self::Model(id) => (
                    "200 OK",
                    json!({
                        "model": "kept-call", "model_id": id,
                        "provider_name": "fake-provider", "model_display_name": "Kept model",
                        "api_url": "http://fake-provider", "tools": [], "total_tokens": 0,
                        "context_window_tokens": 4096, "thinking": false, "yolo": true,
                        "context_stats": {"message_count": 1, "total_tokens": 0}
                    }),
                ),
                _ => unavailable(),
            },
            _ => (
                "404 Not Found",
                json!({"detail": "unexpected test request"}),
            ),
        }
    }
}

async fn run(args: &[&str], home: &Path, stderr: Option<Stdio>) -> Output {
    let mut command = e2e::wing_command(args, home);
    command
        .env_clear()
        .env("HOME", home)
        .env("WING_HOME", home)
        .env("WING_GATEWAY_CMD", home.join("disabled-gateway-autostart"))
        .current_dir(home);
    if let Some(path) = std::env::var_os("LLVM_PROFILE_FILE") {
        command.env("LLVM_PROFILE_FILE", path);
    }
    if let Some(stderr) = stderr {
        command.stderr(stderr);
    }
    let child = command.spawn().unwrap();
    tokio::time::timeout(e2e::RUN_TIMEOUT, child.wait_with_output())
        .await
        .unwrap_or_else(|_| panic!("wing {args:?} timed out"))
        .unwrap()
}

async fn dispatch(tag: &str, args: &[&str], reply: Reply) -> (Output, Vec<Request>) {
    dispatch_with_stderr(tag, args, reply, None).await
}

async fn dispatch_with_stderr(
    tag: &str,
    args: &[&str],
    reply: Reply,
    stderr: Option<Stdio>,
) -> (Output, Vec<Request>) {
    let requests = Arc::new(Mutex::new(Vec::new()));
    let (home, _) = e2e::start_fake_gateway(
        "wing-run-resume-model",
        tag,
        Arc::clone(&requests),
        move |mut stream, requests| async move {
            let mut buffer = Vec::new();
            while let Some((head, body)) = e2e::read_request(&mut stream, &mut buffer).await {
                let method = head.split_whitespace().next().unwrap();
                let target = e2e::request_target(&head);
                let (status, response) = if (method, target) == ("GET", "/api/health") {
                    ("200 OK", json!({"service": "wing-gateway", "status": "ok", "version": "0.0.0-e2e", "uptime": 1}))
                } else {
                    requests.lock().unwrap().push(Request {
                        method: method.into(),
                        target: target.into(),
                        body: if body.is_empty() { Value::Null } else { serde_json::from_slice(&body).unwrap() },
                    });
                    reply.respond(method, target)
                };
                if e2e::send_json_with_status(&mut stream, status, &response.to_string()).await.is_err() {
                    break;
                }
            }
        },
    )
    .await;
    let home = TestHome(home);
    let output = run(args, &home.0, stderr).await;
    let requests = std::mem::take(&mut *requests.lock().unwrap());
    (output, requests)
}

fn assert_requests(requests: &[Request], expected: &[(&str, &str)]) {
    let actual: Vec<_> = requests
        .iter()
        .map(|request| (request.method.as_str(), request.target.as_str()))
        .collect();
    assert_eq!(actual, expected, "gateway trace: {requests:?}");
}

const RESUME: (&str, &str) = ("POST", "/api/session/resume");
const SEND: (&str, &str) = ("POST", "/api/session/send");
const INFO: (&str, &str) = ("GET", "/api/session/info?session_id=s1");

fn assert_resumed(requests: &[Request]) {
    assert_requests(requests, &[RESUME, SEND, INFO]);
    assert_eq!(requests[0].body, json!({"session_id": "s1"}));
    assert_eq!(
        requests[1].body,
        json!({"session_id": "s1", "content": "ping"})
    );
}

fn receipt(output: &Output) -> (&str, &str) {
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    (
        std::str::from_utf8(&output.stdout).unwrap(),
        std::str::from_utf8(&output.stderr).unwrap(),
    )
}

fn assert_model(output: &Value, model: &str, id: Option<&str>) {
    assert_eq!(output.get("model"), Some(&json!(model)), "{output}");
    assert_eq!(output.get("model_id"), Some(&json!(id)), "{output}");
}

fn assert_ignored(stderr: &str) {
    assert_eq!(stderr.matches(IGNORED).count(), 1, "{stderr}");
    assert!(
        stderr.contains("wing update <sid> --model <id>"),
        "{stderr}"
    );
    assert!(!stderr.contains("unused-id"), "{stderr}");
}

fn assert_info_unavailable(stderr: &str) {
    assert_eq!(stderr.matches(ACCEPTED).count(), 1, "{stderr}");
    assert!(stderr.contains("wing info <sid>"), "{stderr}");
}

#[tokio::test]
async fn resume_model_json_uses_session_info() {
    let args = ["run", "-r", "s1", "-m", "unused-id", "-p", "ping", "--json"];
    let (output, requests) = dispatch("json-info", &args, Reply::Model(Some("kept-id"))).await;
    assert_resumed(&requests);
    let (stdout, stderr) = receipt(&output);
    let output: Value = serde_json::from_str(stdout).unwrap();
    assert_model(&output, "kept-call", Some("kept-id"));
    assert_eq!(output["provider"], "fake-provider");
    assert_eq!(output["model_display_name"], "Kept model");
    assert_ignored(stderr);
    assert!(!stderr.contains(ACCEPTED), "{stderr}");
}

#[tokio::test]
async fn resume_model_text_uses_session_info() {
    let args = [
        "run",
        "--resume",
        "s1",
        "--model",
        "unused-id",
        "-p",
        "ping",
    ];
    let (output, requests) = dispatch("text-info", &args, Reply::Model(Some("kept-id"))).await;
    assert_resumed(&requests);
    let (stdout, stderr) = receipt(&output);
    assert!(
        stdout.lines().any(|line| line == "model:       kept-call"),
        "{stdout}"
    );
    assert!(
        stdout.lines().any(|line| line == "model_id:    kept-id"),
        "{stdout}"
    );
    assert_ignored(stderr);
    assert!(!stderr.contains(ACCEPTED), "{stderr}");
}

#[tokio::test]
async fn resume_model_json_is_unknown_when_info_fails() {
    let args = ["run", "-r", "s1", "-m", "unused-id", "-p", "ping", "--json"];
    let (output, requests) = dispatch("json-unavailable", &args, Reply::InfoUnavailable).await;
    assert_resumed(&requests);
    let (stdout, stderr) = receipt(&output);
    let output: Value = serde_json::from_str(stdout).unwrap();
    assert_model(&output, "", None);
    assert_eq!(output.get("provider"), Some(&Value::Null));
    assert_eq!(output.get("model_display_name"), Some(&Value::Null));
    assert_ignored(stderr);
    assert_info_unavailable(stderr);
}

#[tokio::test]
async fn resume_model_text_is_unknown_when_info_fails() {
    let args = [
        "run",
        "--resume",
        "s1",
        "--model",
        "unused-id",
        "-p",
        "ping",
    ];
    let (output, requests) = dispatch("text-unavailable", &args, Reply::InfoUnavailable).await;
    assert_resumed(&requests);
    let (stdout, stderr) = receipt(&output);
    assert!(
        stdout.lines().any(|line| line == "model:       unknown"),
        "{stdout}"
    );
    assert!(
        !stdout.contains("model_id:") && !stdout.contains("unused-id"),
        "{stdout}"
    );
    assert_ignored(stderr);
    assert_info_unavailable(stderr);
}

#[tokio::test]
async fn resume_without_model_still_warns_when_info_fails() {
    let args = ["run", "-r", "s1", "-p", "ping", "--json"];
    let (output, requests) = dispatch("no-override", &args, Reply::InfoUnavailable).await;
    assert_resumed(&requests);
    let (stdout, stderr) = receipt(&output);
    assert_model(&serde_json::from_str(stdout).unwrap(), "", None);
    assert!(!stderr.contains(IGNORED), "{stderr}");
    assert_info_unavailable(stderr);
}

#[tokio::test]
async fn resume_preserves_a_null_model_id_from_session_info() {
    let args = [
        "run",
        "-r",
        "s1",
        "--model",
        "unused-id",
        "-p",
        "ping",
        "--json",
    ];
    let (output, requests) = dispatch("null-model-id", &args, Reply::Model(None)).await;
    assert_resumed(&requests);
    let (stdout, stderr) = receipt(&output);
    assert_model(&serde_json::from_str(stdout).unwrap(), "kept-call", None);
    assert_ignored(stderr);
    assert!(!stderr.contains(ACCEPTED), "{stderr}");
}

#[tokio::test]
async fn create_model_still_falls_back_to_the_submitted_model_id() {
    let args = ["run", "-m", "new-id", "-p", "ping", "--json"];
    let (output, requests) = dispatch("create-model", &args, Reply::InfoUnavailable).await;
    assert_requests(&requests, &[("POST", "/api/session/create"), SEND, INFO]);
    assert_eq!(requests[0].body["agent"]["model_id"], "new-id");
    let (stdout, stderr) = receipt(&output);
    assert_model(
        &serde_json::from_str(stdout).unwrap(),
        "new-id",
        Some("new-id"),
    );
    assert!(
        !stderr.contains(IGNORED) && !stderr.contains(ACCEPTED),
        "{stderr}"
    );
}

#[tokio::test]
async fn resume_and_send_errors_do_not_report_acceptance() {
    let args = ["run", "-r", "s1", "-m", "unused-id", "-p", "ping", "--json"];
    for (tag, reply, expected) in [
        ("resume-failed", Reply::ResumeFailed, &[RESUME][..]),
        ("send-failed", Reply::SendFailed, &[RESUME, SEND][..]),
    ] {
        let (output, requests) = dispatch(tag, &args, reply).await;
        assert_requests(&requests, expected);
        assert_eq!(output.status.code(), Some(1), "{output:?}");
        assert!(output.stdout.is_empty(), "{output:?}");
        let stderr = std::str::from_utf8(&output.stderr).unwrap();
        assert!(stderr.contains("wing run error:"), "{stderr}");
        assert_ignored(stderr);
        assert!(!stderr.contains(ACCEPTED), "{stderr}");
    }
}

#[cfg(unix)]
#[tokio::test]
async fn resume_succeeds_when_stderr_is_closed() {
    for (tag, model_flag) in [
        ("closed-stderr-with-model", &["-m", "unused-id"][..]),
        ("closed-stderr-without-model", &[][..]),
    ] {
        let mut args = vec!["run", "-r", "s1", "-p", "ping", "--json"];
        args.extend_from_slice(model_flag);
        let (output, requests) = dispatch_with_stderr(
            tag,
            &args,
            Reply::InfoUnavailable,
            Some(e2e::closed_stdout()),
        )
        .await;
        let (stdout, _) = receipt(&output);
        assert_resumed(&requests);
        assert_model(&serde_json::from_str(stdout).unwrap(), "", None);
    }
}

#[tokio::test]
async fn run_help_documents_model_override_scope() {
    let home = TestHome(e2e::scratch_home("wing-run-resume-model", "help"));
    let output = run(&["run", "--help"], &home.0, None).await;
    let (stdout, _) = receipt(&output);
    let model_help = stdout.split_once("--model <MODEL>").unwrap().1;
    let (model_help, _) = model_help.split_once("--agent <AGENT>").unwrap();
    assert!(
        model_help.contains("Create-time only") && model_help.contains("`-r`"),
        "{model_help}"
    );
}
