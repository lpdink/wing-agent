#[allow(dead_code)]
#[path = "common/e2e.rs"]
mod e2e;

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use serde_json::{Value, json};

use e2e::{read_request, run_wing_with_env, send_json_with_status, start_fake_gateway};

const CREATE_COMMANDS: &[&[&str]] = &[
    &["wake", "--every", "30m", "-p", "sample"],
    &["watch", "child", "--times", "3"],
];

#[derive(Debug)]
struct Request {
    line: String,
    body: Value,
}

type Requests = Arc<Mutex<Vec<Request>>>;

struct Gateway {
    home: PathBuf,
    requests: Requests,
}

impl Gateway {
    async fn start(tag: &str) -> Self {
        let requests = Requests::default();
        let (home, _) = start_fake_gateway(
            "wing-wake-target",
            tag,
            requests.clone(),
            |mut stream, requests| async move {
                let mut buffer = Vec::new();
                while let Some((head, bytes)) = read_request(&mut stream, &mut buffer).await {
                    let line = head.lines().next().unwrap_or_default();
                    let body = if bytes.is_empty() {
                        Value::Null
                    } else {
                        serde_json::from_slice(&bytes).unwrap()
                    };
                    let (status, reply) = match line {
                        "GET /api/health HTTP/1.1" => (
                            "200 OK",
                            json!({"service": "wing-gateway", "status": "ok", "version": "test", "uptime": 1}),
                        ),
                        "POST /api/wake/create HTTP/1.1" => (
                            "200 OK",
                            json!({"wake": {
                                "id": 7,
                                "kind": body["kind"],
                                "source_session_id": body["source_session_id"],
                                "target_session_id": body["target_session_id"],
                                "on_events": "done,ask",
                                "spec": body["spec"],
                                "prompt": body["prompt"],
                                "state": "active"
                            }}),
                        ),
                        _ => ("404 Not Found", json!({"detail": "unexpected synthetic route"})),
                    };
                    requests.lock().unwrap().push(Request {
                        line: line.to_string(),
                        body,
                    });
                    if send_json_with_status(&mut stream, status, &reply.to_string())
                        .await
                        .is_err()
                    {
                        break;
                    }
                }
            },
        )
        .await;
        std::fs::create_dir(home.join("user")).unwrap();
        Self { home, requests }
    }

    async fn run(
        &self,
        args: &[&str],
        caller: Option<&str>,
    ) -> (i32, String, String, Vec<Request>) {
        let user_home = self.home.join("user");
        let disabled_gateway = self.home.join("no-gateway");
        let mut env = vec![
            ("HOME", user_home.to_str().unwrap()),
            ("WING_GATEWAY_CMD", disabled_gateway.to_str().unwrap()),
            ("NO_PROXY", "127.0.0.1"),
            ("no_proxy", "127.0.0.1"),
        ];
        if let Some(caller) = caller {
            env.push(("WING_SESSION_ID", caller));
        }
        let (code, stdout, stderr) = run_wing_with_env(args, &self.home, &env).await;
        let requests = std::mem::take(&mut *self.requests.lock().unwrap());
        (code, stdout, stderr, requests)
    }
}

impl Drop for Gateway {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.home);
    }
}

#[tokio::test]
async fn rejects_explicit_empty_targets_before_contacting_gateway() {
    let gateway = Gateway::start("empty").await;
    for base in CREATE_COMMANDS {
        for mode in [&[][..], &["--json"][..]] {
            for caller in [None, Some("caller")] {
                for empty in [&["--to", ""][..], &["--to", "   "], &["--to="]] {
                    let args = [*base, empty, mode].concat();
                    assert_empty_target(&gateway, &args, caller).await;
                }
            }
        }
    }
    let args = [CREATE_COMMANDS[0], &["--to", "\u{2003}\u{3000}"]].concat();
    assert_empty_target(&gateway, &args, Some("caller")).await;
}

async fn assert_empty_target(gateway: &Gateway, args: &[&str], caller: Option<&str>) {
    let (code, stdout, stderr, requests) = gateway.run(args, caller).await;
    assert!(requests.is_empty(), "{args:?} / {caller:?}: {requests:?}");
    assert_eq!(code, 1, "{args:?} / {caller:?}: {stderr}");
    assert!(stdout.is_empty(), "{args:?}: {stdout}");
    assert!(stderr.contains("--to must not be empty"), "{stderr}");
    assert!(
        stderr.contains("omit --to to use WING_SESSION_ID"),
        "{stderr}"
    );
}

#[tokio::test]
async fn creates_once_for_explicit_and_default_targets() {
    let gateway = Gateway::start("valid").await;
    for base in CREATE_COMMANDS {
        for mode in [&[][..], &["--json"][..]] {
            for (caller, to, expected) in [
                (Some("caller"), &[][..], "caller"),
                (Some("caller"), &["--to", " other "], "other"),
                (None, &["--to", "other"], "other"),
            ] {
                let args = [*base, to, mode].concat();
                let (code, stdout, stderr, requests) = gateway.run(&args, caller).await;
                assert_eq!(code, 0, "{args:?}: {stderr}");
                assert!(stderr.is_empty(), "{args:?}: {stderr}");
                let [health, create] = requests.as_slice() else {
                    panic!("{args:?}: {requests:?}");
                };
                assert_eq!(health.line, "GET /api/health HTTP/1.1");
                assert_eq!(create.line, "POST /api/wake/create HTTP/1.1");
                let body = if base[0] == "wake" {
                    json!({"kind": "timer", "target_session_id": expected,
                           "spec": "every:30m", "prompt": "sample"})
                } else {
                    json!({"kind": "session", "target_session_id": expected,
                           "source_session_id": "child", "times": 3})
                };
                assert_eq!(create.body, body, "{args:?}");
                if mode.is_empty() {
                    assert!(
                        stdout
                            .lines()
                            .any(|line| line == format!("target:  {expected}"))
                    );
                } else {
                    let output: Value = serde_json::from_str(&stdout).unwrap();
                    assert_eq!(output["wake"]["target_session_id"], expected);
                }
            }
        }
    }
}

#[tokio::test]
async fn no_target_and_mode_errors_stay_local() {
    let gateway = Gateway::start("usage").await;
    for base in CREATE_COMMANDS {
        for mode in [&[][..], &["--json"][..]] {
            assert_rejected(
                &gateway,
                &[*base, mode].concat(),
                1,
                "no target session: set WING_SESSION_ID or pass --to <sid>",
            )
            .await;
        }
        assert_rejected(
            &gateway,
            &[*base, &["--to"]].concat(),
            2,
            "a value is required for '--to <SID>'",
        )
        .await;
        assert_rejected(
            &gateway,
            &[base[0], "--cancel", "7", "--to="],
            1,
            "--cancel only takes --json",
        )
        .await;
    }
    assert_rejected(
        &gateway,
        &["wake", "--list", "--to="],
        1,
        "--list does not take --to",
    )
    .await;
    assert_rejected(
        &gateway,
        &["watch", "--list", "--to="],
        1,
        "--list cannot be combined with --to",
    )
    .await;
}

async fn assert_rejected(gateway: &Gateway, args: &[&str], expected_code: i32, diagnostic: &str) {
    let (code, stdout, stderr, requests) = gateway.run(args, None).await;
    assert!(requests.is_empty(), "{args:?}: {requests:?}");
    assert_eq!(code, expected_code, "{args:?}: {stderr}");
    assert!(stdout.is_empty(), "{args:?}: {stdout}");
    assert!(stderr.contains(diagnostic), "{args:?}: {stderr}");
}

#[tokio::test]
async fn help_explains_when_the_environment_target_is_used() {
    let gateway = Gateway::start("help").await;
    for command in ["wake", "watch"] {
        let (code, stdout, stderr, requests) = gateway.run(&[command, "--help"], None).await;
        assert!(requests.is_empty(), "{command}: {requests:?}");
        assert_eq!(code, 0, "{command}: {stderr}");
        assert!(
            stdout.contains("WING_SESSION_ID` only when --to is omitted"),
            "{stdout}"
        );
    }
}
