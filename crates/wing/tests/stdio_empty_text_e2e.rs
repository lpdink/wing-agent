//! Empty text is rejected before the stdio client can reach or start a gateway.

#[allow(dead_code)]
#[path = "common/e2e.rs"]
mod e2e;

use std::path::Path;
use std::process::{Output, Stdio};
use std::sync::{Arc, Mutex};

use e2e::{
    RUN_TIMEOUT, ScriptedEvents, read_request, request_path, scratch_home, send_connected,
    send_json_with_status, upgrade_websocket, wait_for_ws_disconnect, wing_command,
};
use serde_json::{Value, json};
use tokio::io::AsyncWriteExt;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Notify;
use tokio::task::JoinSet;

const FORMATS: [&str; 3] = ["text", "json", "stream-json"];
const RESUME: &[&str] = &[
    "-r", "old-A", "-m", "model-B", "--effort", "high", "--tag", "night",
];
const ADOPT: &[&str] = &[
    "--session-id",
    "adopt-A",
    "-m",
    "model-B",
    "--effort",
    "high",
    "--tag",
    "night",
];
const DIRECTED: &[&str] = &["-r", "old-A", "--tool-call-id", "tc-1"];
const STDIN_USER: &str =
    "{\"type\":\"user\",\"message\":{\"role\":\"user\",\"content\":\"from-stdin\"}}\n";
const MISSING_PROMPT: &[u8] = b"wing error: no prompt provided\n";
const RESULT_TEXT: &str = "fixture result";

#[derive(Debug, PartialEq)]
struct Session {
    model: String,
    effort: String,
    tags: Vec<String>,
}

impl Default for Session {
    fn default() -> Self {
        Self {
            model: "model-A".into(),
            effort: "low".into(),
            tags: vec!["keep".into()],
        }
    }
}

#[derive(Debug, Default)]
struct Observed {
    connections: usize,
    requests: Vec<(String, Value)>,
    existing_session: Session,
}

struct Gateway {
    observed: Mutex<Observed>,
    sent: Notify,
    reject_subscription: bool,
}

async fn serve(mut stream: TcpStream, gateway: Arc<Gateway>) {
    let mut buffer = Vec::new();
    while let Some((head, body)) = read_request(&mut stream, &mut buffer).await {
        let path = request_path(&head);
        let body = if body.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&body).unwrap()
        };
        let (status, response) = {
            let mut observed = gateway.observed.lock().unwrap();
            observed.requests.push((path.to_owned(), body.clone()));
            respond(
                path,
                &body,
                &mut observed.existing_session,
                gateway.reject_subscription,
            )
        };
        if path == "/ws" {
            serve_events(stream, &head, &gateway).await;
            return;
        }
        if send_json_with_status(&mut stream, status, &response.to_string())
            .await
            .is_err()
        {
            return;
        }
        if path == "/api/session/send" {
            gateway.sent.notify_one();
        }
    }
}

fn respond(
    path: &str,
    body: &Value,
    existing: &mut Session,
    reject: bool,
) -> (&'static str, Value) {
    let response = match path {
        "/api/health" => {
            json!({"service":"wing-gateway", "status":"ok", "version":"test", "uptime":1})
        }
        "/api/settings/status" => {
            json!({"valid":true, "setup_mode":false, "problems":[], "fingerprint":"fixture"})
        }
        "/api/session/create" => json!({
            "session_id": body["session_id"].as_str().unwrap_or("new-A"),
            "template_name": "default", "workspace": null, "backend": "memory",
        }),
        "/api/session/resume" => {
            if let Some(model) = body["agent"]["model_id"].as_str() {
                existing.model = model.into();
            }
            if let Some(effort) = body["agent"]["effort"].as_str() {
                existing.effort = effort.into();
            }
            json!({"session_id": "old-A"})
        }
        "/api/session/tag" => {
            let tags = if body["session_id"] == "old-A" {
                if let Some(added) = body["add"].as_array() {
                    existing
                        .tags
                        .extend(added.iter().map(|tag| tag.as_str().unwrap().into()));
                }
                json!(existing.tags)
            } else {
                json!(["night"])
            };
            json!({"ok":true, "session_id":body["session_id"], "tags":tags})
        }
        "/api/session/subscribe" if reject => {
            return (
                "400 Bad Request",
                json!({"detail":"fixture rejected subscription"}),
            );
        }
        "/api/session/subscribe" => json!({"ok":true}),
        "/api/session/send" => json!({"ok":true, "request_id":"fixture"}),
        _ => {
            return (
                "404 Not Found",
                json!({"detail":"unexpected fixture request"}),
            );
        }
    };
    ("200 OK", response)
}

async fn serve_events(stream: TcpStream, head: &str, gateway: &Gateway) {
    let mut ws = upgrade_websocket(stream, head).await.unwrap();
    if send_connected(&mut ws, "fixture").await.is_err() {
        return;
    }
    // Empty-prompt cases close the socket without sending a prompt.
    tokio::select! {
        _ = gateway.sent.notified() => {},
        _ = futures_util::StreamExt::next(&mut ws) => return,
    }
    let subscription = gateway
        .observed
        .lock()
        .unwrap()
        .requests
        .iter()
        .find(|(path, _)| path == "/api/session/subscribe")
        .map(|(_, body)| body.clone());
    let mut events = ScriptedEvents {
        ws: &mut ws,
        subscription: subscription.as_ref(),
    };
    let session_id = subscription.as_ref().map(|body| &body["session_id"]);
    let result = json!({
        "type":"turn_result", "session_id":session_id, "created_at":"2026-01-01T00:00:00",
        "request_id":"fixture", "uuid":"result-1", "subtype":"success", "is_error":false,
        "num_turns":1, "duration_ms":5, "result":RESULT_TEXT,
    });
    if events.send(result).await.is_ok() {
        wait_for_ws_disconnect(ws).await;
    }
}

fn configure(home: &Path, port: u16) {
    std::fs::write(
        home.join("core/config.yaml"),
        format!("gateway:\n  host: 127.0.0.1\n  port: {port}\n"),
    )
    .unwrap();
}

async fn invoke(home: &Path, args: &[&str], stdin: Option<&str>) -> Output {
    let mut command = wing_command(args, home);
    command
        .env_clear()
        .env("HOME", home)
        .env("WING_HOME", home)
        .env("WING_GATEWAY_CMD", home.join("fake-gateway"))
        .current_dir(home);
    // Instrumented CLI children need the runner's profile path outside the scratch directory.
    if let Some(profile) = std::env::var_os("LLVM_PROFILE_FILE") {
        command.env("LLVM_PROFILE_FILE", profile);
    }
    if stdin.is_some() {
        command.stdin(Stdio::piped());
    }
    let mut child = command.spawn().unwrap();
    tokio::time::timeout(RUN_TIMEOUT, async {
        if let Some(text) = stdin {
            child
                .stdin
                .take()
                .unwrap()
                .write_all(text.as_bytes())
                .await
                .unwrap();
        }
        child.wait_with_output().await.unwrap()
    })
    .await
    .unwrap_or_else(|_| panic!("wing {args:?} did not exit"))
}

async fn run(args: &[&str], stdin: Option<&str>, reject_subscription: bool) -> (Output, Observed) {
    let home = scratch_home("wing-empty-text", &uuid::Uuid::new_v4().to_string());
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    configure(&home, addr.port());
    let gateway = Arc::new(Gateway {
        observed: Mutex::default(),
        sent: Notify::new(),
        reject_subscription,
    });
    let mut handlers = JoinSet::new();
    let output = {
        let invocation = invoke(&home, args, stdin);
        tokio::pin!(invocation);
        loop {
            tokio::select! {
                connection = listener.accept() => {
                    let (stream, _) = connection.unwrap();
                    gateway.observed.lock().unwrap().connections += 1;
                    handlers.spawn(serve(stream, Arc::clone(&gateway)));
                }
                output = &mut invocation => break output,
            }
        }
    };
    // Drain connections queued before process exit, even if they carried no HTTP request.
    let marker = TcpStream::connect(addr).await.unwrap();
    let marker_addr = marker.local_addr().unwrap();
    loop {
        let (stream, peer) = listener.accept().await.unwrap();
        if peer == marker_addr {
            break;
        }
        gateway.observed.lock().unwrap().connections += 1;
        handlers.spawn(serve(stream, Arc::clone(&gateway)));
    }
    tokio::time::timeout(RUN_TIMEOUT, async {
        while let Some(result) = handlers.join_next().await {
            result.unwrap();
        }
    })
    .await
    .expect("fake gateway connections did not close");
    std::fs::remove_dir_all(home).unwrap();
    (
        output,
        std::mem::take(&mut gateway.observed.lock().unwrap()),
    )
}

fn assert_empty_error(output: &Output, args: &[&str]) {
    assert_eq!(output.status.code(), Some(1), "{args:?}: {output:?}");
    assert!(output.stdout.is_empty(), "{args:?}: {output:?}");
    assert_eq!(output.stderr, MISSING_PROMPT, "{args:?}: {output:?}");
}

fn assert_untouched(observed: &Observed, args: &[&str]) {
    assert_eq!(observed.existing_session, Session::default(), "{args:?}");
    assert!(observed.requests.is_empty(), "{args:?}: {observed:?}");
    assert_eq!(observed.connections, 0, "{args:?}: {observed:?}");
}

#[tokio::test]
async fn empty_text_never_contacts_the_gateway() {
    for session in [&[][..], RESUME, ADOPT, DIRECTED] {
        for spelling in [
            &["-p", ""][..],
            &["--prompt", "", "--input-format", "text"],
            &["-p="],
            &["--prompt=", "--input-format", "text"],
        ] {
            for format in FORMATS {
                let args = [session, spelling, &["--output-format", format]].concat();
                let (output, observed) = run(&args, None, false).await;
                assert_empty_error(&output, &args);
                assert_untouched(&observed, &args);
            }
        }
    }
}

#[tokio::test]
async fn empty_text_preempts_a_gateway_subscription_rejection() {
    let args = [RESUME, &["-p", ""]].concat();
    let (output, observed) = run(&args, None, true).await;
    assert_empty_error(&output, &args);
    assert_untouched(&observed, &args);
}

#[cfg(unix)]
#[tokio::test]
async fn empty_text_does_not_autostart_a_gateway() {
    use std::os::unix::fs::PermissionsExt;

    for format in FORMATS {
        let home = scratch_home("wing-empty-text-cold", format);
        let socket = tokio::net::TcpSocket::new_v4().unwrap();
        socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
        configure(&home, socket.local_addr().unwrap().port());
        let program = home.join("fake-gateway");
        let marker = home.join("started");
        std::fs::write(
            &program,
            "#!/bin/sh\nprintf started > \"$WING_HOME/started\"\nexit 42\n",
        )
        .unwrap();
        std::fs::set_permissions(program, std::fs::Permissions::from_mode(0o700)).unwrap();
        let args = ["-p", "", "--output-format", format];
        let output = invoke(&home, &args, None).await;
        let started = marker.exists();
        std::fs::remove_dir_all(home).unwrap();
        assert!(!started, "{args:?}: {output:?}");
        assert_empty_error(&output, &args);
    }
}

#[tokio::test]
async fn earlier_argument_errors_keep_their_priority() {
    for (args, code, diagnostic) in [
        (
            &["-r", "old-A", "--session-id", "adopt-A", "-p", ""][..],
            1,
            "are mutually exclusive",
        ),
        (
            &["--resume-session-at", "3", "-p", ""],
            1,
            "--resume-session-at=3",
        ),
        (&["-p"], 2, "a value is required"),
    ] {
        let (output, observed) = run(args, None, false).await;
        assert_eq!(output.status.code(), Some(code), "{args:?}: {output:?}");
        assert!(output.stdout.is_empty(), "{args:?}: {output:?}");
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert!(stderr.contains(diagnostic), "{args:?}: {stderr}");
        assert!(!stderr.contains("no prompt provided"), "{args:?}: {stderr}");
        assert_untouched(&observed, args);
    }
}

async fn assert_success(
    args: &[&str],
    stdin: Option<&str>,
    format: &str,
    session: &str,
    content: &str,
) {
    let (output, observed) = run(args, stdin, false).await;
    assert_eq!(output.status.code(), Some(0), "{args:?}: {output:?}");
    assert_eq!(
        output.stderr,
        format!("session_id: {session}\n").as_bytes(),
        "{args:?}: {output:?}"
    );
    let mut dispatch = observed.requests.iter().filter(|(path, _)| {
        ["/api/session/subscribe", "/api/session/send"].contains(&path.as_str())
    });
    let (path, body) = dispatch.next().expect("subscription must precede send");
    assert_eq!(path, "/api/session/subscribe", "{args:?}");
    assert_eq!(body["session_id"], session, "{args:?}");
    let (path, body) = dispatch.next().expect("one prompt must be sent");
    assert_eq!(path, "/api/session/send", "{args:?}");
    assert_eq!(
        *body,
        json!({"session_id": session, "content": content}),
        "{args:?}"
    );
    assert!(dispatch.next().is_none(), "{args:?}: {observed:?}");
    let stdout = String::from_utf8(output.stdout).unwrap();
    if format == "text" {
        assert_eq!(stdout, format!("{RESULT_TEXT}\n"), "{args:?}");
    } else {
        let result: Value =
            serde_json::from_str(&stdout).unwrap_or_else(|err| panic!("{args:?}: {err}: {stdout}"));
        assert_eq!(result["type"], "result", "{args:?}");
        assert_eq!(result["subtype"], "success", "{args:?}");
        assert_eq!(result["is_error"], false, "{args:?}");
        assert_eq!(result["session_id"], session, "{args:?}");
        assert_eq!(result["result"], RESULT_TEXT, "{args:?}");
        if format == "stream-json" {
            assert_eq!(stdout.lines().count(), 1, "{args:?}");
            assert!(stdout.ends_with('\n'), "{args:?}");
        }
    }
}

#[tokio::test]
async fn text_and_whitespace_prompts_are_sent_verbatim() {
    for format in FORMATS {
        for prompt in ["go", "   "] {
            let args = [RESUME, &["-p", prompt, "--output-format", format]].concat();
            assert_success(&args, None, format, "old-A", prompt).await;
        }
    }
}

#[tokio::test]
async fn stream_input_supplies_an_omitted_or_empty_cli_prompt() {
    for format in FORMATS {
        for prompt in [&[][..], &["-p", ""]] {
            let args = [
                prompt,
                &["--input-format", "stream-json", "--output-format", format],
            ]
            .concat();
            assert_success(&args, Some(STDIN_USER), format, "new-A", "from-stdin").await;
        }
    }
}

#[tokio::test]
async fn one_shot_cli_prompt_takes_precedence_over_stream_input() {
    for format in ["text", "json"] {
        let args = [
            "-p",
            "from-cli",
            "--input-format",
            "stream-json",
            "--output-format",
            format,
        ];
        assert_success(&args, Some(STDIN_USER), format, "new-A", "from-cli").await;
    }
}
