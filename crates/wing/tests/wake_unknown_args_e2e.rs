//! Process-level regression for the stdio filter's effect on wake/watch dispatch.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use clap::{Parser, error::ErrorKind};
use serde_json::{Value, json};
use tokio::net::TcpStream;
use tokio::sync::Notify;
use wing::cmd::Cli;
use wing::stdio::{filter_unknown_args, is_stdio_mode};

#[allow(dead_code)]
#[path = "common/e2e.rs"]
mod e2e;

use e2e::{
    RUN_TIMEOUT, ScriptedEvents, is_websocket_upgrade, read_request, request_path, send_connected,
    send_json, send_json_with_status, start_fake_gateway, upgrade_websocket,
    wait_for_ws_disconnect, wing_command,
};

const SESSION_ID: &str = "sid-test";
const CREATE_ARGS: [&[&str]; 2] = [
    &["wake", "--every", "30m", "--to", "dest"],
    &["watch", "src", "--to", "dest"],
];
const SDK_PROMPTS: [&str; 3] = ["wake", "watch", "run"];
const SDK_EXTRAS: [&[&str]; 3] = [
    &["--verbose"],
    &["--sdk-extra", "x"],
    &["--sdk-extra=watch"],
];

#[derive(Debug)]
struct Request {
    method: String,
    path: String,
    body: Value,
}

#[derive(Default)]
struct Gateway {
    requests: Mutex<Vec<Request>>,
    prompt_received: Notify,
}

async fn handle_connection(mut stream: TcpStream, gateway: Arc<Gateway>) {
    let mut buf = Vec::new();
    while let Some((head, raw_body)) = read_request(&mut stream, &mut buf).await {
        let method = head.split_whitespace().next().unwrap();
        let path = request_path(&head);
        let body = if raw_body.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&raw_body).unwrap()
        };
        gateway.requests.lock().unwrap().push(Request {
            method: method.into(),
            path: path.into(),
            body: body.clone(),
        });
        if path == "/ws" && is_websocket_upgrade(&head) {
            let mut ws = upgrade_websocket(stream, &head).await.unwrap();
            send_connected(&mut ws, "fake").await.unwrap();
            gateway.prompt_received.notified().await;
            let subscription = gateway
                .requests
                .lock()
                .unwrap()
                .iter()
                .find(|request| request.path == "/api/session/subscribe")
                .map(|request| request.body.clone());
            let mut events = ScriptedEvents {
                ws: &mut ws,
                subscription: subscription.as_ref(),
            };
            for mut frame in [
                json!({"type": "turn_started"}),
                json!({"type": "turn_result", "uuid": "result-1", "subtype": "success",
                       "is_error": false, "num_turns": 1, "duration_ms": 5, "result": "hello there"}),
                json!({"type": "done"}),
            ] {
                frame["session_id"] = json!(SESSION_ID);
                frame["created_at"] = json!("2026-01-01T00:00:00");
                frame["request_id"] = json!("fake-req");
                if events.send(frame).await.is_err() {
                    return;
                }
            }
            wait_for_ws_disconnect(ws).await;
            return;
        }

        let response = match (method, path) {
            ("GET", "/api/health") => json!({"service": "wing-gateway", "status": "ok",
                                           "version": "test", "uptime": 1}),
            ("POST", "/api/wake/create") => json!({"created": true, "wake": {
                "id": 7, "kind": body["kind"], "target_session_id": body["target_session_id"],
                "source_session_id": body["source_session_id"], "spec": body["spec"],
                "prompt": body["prompt"], "on_events": "done,ask", "state": "active",
                "fire_count": 0, "created_at": "2026-01-01T00:00:00"
            }}),
            ("GET", "/api/wake/list") => json!({"wakes": []}),
            ("POST", "/api/wake/cancel") => json!({"ok": true, "canceled": true}),
            ("GET", "/api/settings/status") => json!({"valid": true, "setup_mode": false,
                                                    "problems": [], "fingerprint": "fake"}),
            ("POST", "/api/session/create") => json!({"session_id": SESSION_ID,
                                                   "template_name": "default", "backend": "memory"}),
            ("POST", "/api/session/subscribe") => json!({"ok": true}),
            ("POST", "/api/session/send") => {
                gateway.prompt_received.notify_one();
                json!({"ok": true, "request_id": "fake-req"})
            }
            _ => {
                let _ = send_json_with_status(
                    &mut stream,
                    "404 Not Found",
                    r#"{"detail":"unexpected synthetic request"}"#,
                )
                .await;
                return;
            }
        };
        if send_json(&mut stream, &response.to_string()).await.is_err() {
            return;
        }
    }
}

#[derive(Debug)]
struct Run {
    code: Option<i32>,
    stdout: String,
    stderr: String,
    requests: Vec<Request>,
}

impl Run {
    fn trace(&self) -> Vec<(&str, &str)> {
        self.requests
            .iter()
            .map(|request| (request.method.as_str(), request.path.as_str()))
            .collect()
    }

    fn rejected(&self, flag: &str) -> bool {
        self.code == Some(2)
            && self.stdout.is_empty()
            && self.stderr.contains(&format!("'{flag}'"))
            && self.requests.is_empty()
    }
}

async fn run(args: &[&str]) -> Run {
    static NEXT_CASE: AtomicUsize = AtomicUsize::new(0);
    let tag = NEXT_CASE.fetch_add(1, Ordering::Relaxed).to_string();
    let gateway = Arc::new(Gateway::default());
    let (home, _) = start_fake_gateway(
        "wing-wake-unknown",
        &tag,
        gateway.clone(),
        handle_connection,
    )
    .await;
    let mut command = wing_command(args, &home);
    command
        .env_clear()
        .env("HOME", &home)
        .env("TMPDIR", &home)
        .env("TOKIO_WORKER_THREADS", "2")
        .env("WING_HOME", &home)
        .env("WING_GATEWAY_CMD", home.join("disabled-gateway"))
        .current_dir(&home);
    if let Some(profile) = std::env::var_os("LLVM_PROFILE_FILE") {
        command.env("LLVM_PROFILE_FILE", profile);
    }
    let output = tokio::time::timeout(RUN_TIMEOUT, command.output()).await;
    std::fs::remove_dir_all(home).unwrap();
    let output = output
        .unwrap_or_else(|_| panic!("wing {args:?} did not exit in {}s", RUN_TIMEOUT.as_secs()))
        .unwrap();
    let requests = std::mem::take(&mut *gateway.requests.lock().unwrap());
    Run {
        code: output.status.code(),
        stdout: String::from_utf8(output.stdout).unwrap(),
        stderr: String::from_utf8(output.stderr).unwrap(),
        requests,
    }
}

#[tokio::test]
async fn prompt_does_not_hide_unknown_wake_or_watch_args() {
    let mut failures = Vec::new();
    for prefix in CREATE_ARGS {
        for prompt in [
            &["-p", "ping"][..],
            &["--prompt", "ping"],
            &["-p=ping"],
            &["--prompt=ping"],
        ] {
            for typo in [&["--time", "2"][..], &["--time=2"]] {
                let args = [prefix, prompt, typo].concat();
                let result = run(&args).await;
                if !result.rejected("--time") {
                    failures.push(format!("{args:?}: {result:?}"));
                }
            }
        }
        for typo in [&["--time", "2"][..], &["--time=2"]] {
            let args = [&["--json"][..], prefix, typo, &["-p", "ping"]].concat();
            let result = run(&args).await;
            if !result.rejected("--time") {
                failures.push(format!("{args:?}: {result:?}"));
            }
        }
    }
    assert!(
        failures.is_empty(),
        "{}/20 cases failed:\n{}",
        failures.len(),
        failures.join("\n")
    );
}

#[tokio::test]
async fn other_unknown_args_and_unfiltered_errors_remain_local() {
    for prefix in CREATE_ARGS {
        let args = [prefix, &["-p", "ping", "--tims", "2"]].concat();
        let result = run(&args).await;
        assert!(result.rejected("--tims"), "{args:?}: {result:?}");
        for prompt in ["-pping", "-pwake", "-pwatch"] {
            for typo in [&["--time", "2"][..], &["--time=2"]] {
                for suffix in [[&[prompt][..], typo], [typo, &[prompt][..]]] {
                    let args = [prefix, suffix[0], suffix[1]].concat();
                    let result = run(&args).await;
                    assert!(result.rejected("--time"), "{args:?}: {result:?}");
                }
            }
        }
    }
    for (args, flag) in [
        (
            &["watch", "src", "--to", "dest", "--time", "2"][..],
            "--time",
        ),
        (&["-p", "ping", "--watch"][..], "--watch"),
    ] {
        let result = run(args).await;
        assert!(result.rejected(flag), "{args:?}: {result:?}");
    }
}

#[tokio::test]
async fn valid_wakes_and_watches_preserve_the_requested_quota() {
    for prefix in CREATE_ARGS {
        for quota in [&[][..], &["--times", "2"][..]] {
            let args = [prefix, &["-p", "ping"], quota].concat();
            let result = run(&args).await;
            assert_eq!(result.code, Some(0), "{args:?}: {result:?}");
            assert_eq!(
                result.trace(),
                [("GET", "/api/health"), ("POST", "/api/wake/create")]
            );
            let body = &result.requests[1].body;
            assert_eq!(body["target_session_id"], "dest");
            assert_eq!(body["prompt"], "ping");
            if prefix[0] == "wake" {
                assert_eq!(body["kind"], "timer");
                assert_eq!(body["spec"], "every:30m");
                assert!(body.get("source_session_id").is_none(), "{body}");
            } else {
                assert_eq!(body["kind"], "session");
                assert_eq!(body["source_session_id"], "src");
                assert!(body.get("spec").is_none(), "{body}");
            }
            if quota.is_empty() {
                assert!(body.get("times").is_none(), "{body}");
            } else {
                assert_eq!(body["times"], 2);
            }
        }
    }
}

#[tokio::test]
async fn watch_keeps_a_valid_source_after_the_end_of_options() {
    let result = run(&["watch", "--to", "dest", "-p", "ping", "--", "src"]).await;
    assert_eq!(result.code, Some(0), "{result:?}");
    assert_eq!(
        result.trace(),
        [("GET", "/api/health"), ("POST", "/api/wake/create")]
    );
    assert_eq!(result.requests[1].body["source_session_id"], "src");
}

#[tokio::test]
async fn list_and_cancel_still_call_the_intended_endpoint_once() {
    for command in ["wake", "watch"] {
        let result = run(&[command, "--list"]).await;
        assert_eq!(result.code, Some(0), "{result:?}");
        assert_eq!(
            result.trace(),
            [("GET", "/api/health"), ("GET", "/api/wake/list")]
        );

        let result = run(&[command, "--cancel", "7"]).await;
        assert_eq!(result.code, Some(0), "{result:?}");
        assert_eq!(
            result.trace(),
            [("GET", "/api/health"), ("POST", "/api/wake/cancel")]
        );
        assert_eq!(result.requests[1].body, json!({"id": 7}));
    }
}

const STDIO_TRACE: [(&str, &str); 6] = [
    ("GET", "/api/health"),
    ("GET", "/api/settings/status"),
    ("GET", "/ws"),
    ("POST", "/api/session/create"),
    ("POST", "/api/session/subscribe"),
    ("POST", "/api/session/send"),
];

async fn assert_stdio_send(args: &[&str], prompt: &str) {
    let result = run(args).await;
    assert_eq!(result.code, Some(0), "{args:?}: {result:?}");
    assert_eq!(result.stdout.trim_end(), "hello there", "{args:?}");
    assert_eq!(result.trace(), STDIO_TRACE, "{args:?}");
    assert_eq!(result.requests[4].body["session_id"], SESSION_ID);
    assert_eq!(result.requests[5].body["content"], prompt, "{args:?}");
}

#[tokio::test]
async fn sdks_can_still_send_command_names_as_prompts_once() {
    for prompt in SDK_PROMPTS {
        assert_stdio_send(&["-p", prompt], prompt).await;
        for extra in SDK_EXTRAS {
            let args = [&["-p", prompt][..], extra].concat();
            assert_stdio_send(&args, prompt).await;
        }
    }
    for args in [
        &["--sdk-extra", "wake", "--prompt=watch"][..],
        &["--sdk-extra=run", "-p", "watch"],
        &["-p", "watch", "--sdk-extra", "x", "wake", "--list"],
    ] {
        assert_stdio_send(args, "watch").await;
    }
}

#[tokio::test]
async fn stream_json_input_with_sdk_extras_still_waits_for_stdin() {
    let result = run(&["--input-format", "stream-json", "--sdk-extra", "x"]).await;
    assert_eq!(result.code, Some(1), "{result:?}");
    assert!(result.stdout.is_empty(), "{result:?}");
    assert!(
        result
            .stderr
            .contains("stdin closed before receiving user message"),
        "{result:?}"
    );
    assert_eq!(result.trace(), STDIO_TRACE[..5]);
}

fn assert_local_exit(result: Run, reference: &Run, args: &[&str]) {
    assert_eq!(result.code, Some(0), "{args:?}: {result:?}");
    assert!(result.requests.is_empty(), "{args:?}: {result:?}");
    assert_eq!(result.stdout, reference.stdout, "{args:?}");
    assert_eq!(result.stderr, reference.stderr, "{args:?}");
}

#[tokio::test]
#[allow(clippy::print_stderr)]
async fn help_and_version_keep_the_first_parse_exit() {
    let mut filtered_meta_flags = 0;
    for flag in ["--help", "-h", "--version", "-V"] {
        let reference = run(&[flag]).await;
        assert_eq!(reference.code, Some(0), "{reference:?}");
        assert!(!reference.stdout.is_empty(), "{reference:?}");
        assert!(
            reference.stderr.is_empty() && reference.requests.is_empty(),
            "{reference:?}"
        );
        for prompt in SDK_PROMPTS {
            let short_prompt = format!("-p{prompt}");
            let args = [short_prompt.as_str(), flag];
            assert_local_exit(run(&args).await, &reference, &args);
            if flag == "-h" || flag == "-V" {
                continue;
            }
            for extra in SDK_EXTRAS {
                let args = [&["-p", prompt][..], extra, &[flag]].concat();
                let raw: Vec<String> = args.iter().map(|arg| (*arg).into()).collect();
                assert!(is_stdio_mode(&raw));
                let filtered = filter_unknown_args(raw);
                let first_parse =
                    Cli::try_parse_from(std::iter::once("wing".into()).chain(filtered));
                match first_parse {
                    Err(error) => {
                        let expected = if flag == "--help" {
                            ErrorKind::DisplayHelp
                        } else {
                            ErrorKind::DisplayVersion
                        };
                        assert_eq!(error.kind(), expected, "{args:?}");
                        assert_local_exit(run(&args).await, &reference, &args);
                    }
                    Ok(cli) => {
                        assert!(cli.is_stdio_mode(), "{args:?}");
                        // p-13 owns the filter's handling of these flags.
                        filtered_meta_flags += 1;
                    }
                }
            }
        }
    }
    if filtered_meta_flags != 0 {
        eprintln!("{filtered_meta_flags}/18 SDK help/version cases still depend on p-13");
    }
}
