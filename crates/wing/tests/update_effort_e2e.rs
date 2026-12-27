//! Run the real update command against an isolated, stateful fake gateway.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use serde_json::{Value, json};
use tokio::io::AsyncWriteExt;
use tokio::net::TcpStream;

#[allow(dead_code)]
#[path = "common/e2e.rs"]
mod e2e;

use e2e::{
    RUN_TIMEOUT, read_head, read_request, request_target, send_json_with_status,
    start_fake_gateway, wing_command,
};

const ACCEPT_FENCE: &str = "/test/accept-fence";
const EFFORTS: [&str; 5] = ["low", "medium", "high", "xhigh", "max"];
const INVALID: [&str; 6] = ["", " ", "hihg", "turbo", "HIGH", "high "];
const MODES: [Mode; 4] = [
    Mode {
        loaded: true,
        equals: false,
        json: false,
    },
    Mode {
        loaded: true,
        equals: true,
        json: true,
    },
    Mode {
        loaded: false,
        equals: false,
        json: true,
    },
    Mode {
        loaded: false,
        equals: true,
        json: false,
    },
];

#[derive(Clone, Copy)]
struct Mode {
    loaded: bool,
    equals: bool,
    json: bool,
}

impl Mode {
    fn args<'a>(self, value: Option<&'a str>, joined: &'a str) -> Vec<&'a str> {
        let mut args = vec!["update", "s1"];
        if let Some(value) = value {
            if self.equals {
                args.push(joined);
            } else {
                args.extend(["--effort", value]);
            }
        }
        if !self.loaded || value.is_none() {
            args.extend(["--title", "next"]);
        }
        if !self.loaded {
            args.extend(["--thinking", "off"]);
        }
        if self.json {
            args.push("--json");
        }
        args
    }
}

#[derive(Debug)]
struct Request {
    method: String,
    path: String,
    body: Vec<u8>,
}

struct Session {
    connections: usize,
    requests: Vec<Request>,
    loaded: bool,
    fields: Value,
    updates: usize,
}

impl Session {
    fn new(loaded: bool) -> Self {
        Self {
            connections: 0,
            requests: Vec::new(),
            loaded,
            fields: original_fields(),
            updates: 0,
        }
    }
}

fn original_fields() -> Value {
    json!({"title": "old", "thinking": true, "reasoning_effort": "medium"})
}

async fn serve(mut stream: TcpStream, session: Arc<Mutex<Session>>) {
    let mut buffer = Vec::new();
    while let Some((head, body)) = read_request(&mut stream, &mut buffer).await {
        let method = head.split_whitespace().next().unwrap();
        let path = request_target(&head);
        if path == ACCEPT_FENCE {
            send_json_with_status(&mut stream, "200 OK", "{}")
                .await
                .unwrap();
            return;
        }
        let (status, reply) = {
            let mut session = session.lock().unwrap();
            let reply = match (method, path) {
                ("GET", "/api/health") => (
                    "200 OK",
                    json!({"service": "wing-gateway", "status": "ok", "version": "test", "uptime": 1}),
                ),
                ("POST", "/api/session/update") if session.loaded => {
                    let update: Value = serde_json::from_slice(&body).unwrap();
                    for (field, value) in update.as_object().unwrap() {
                        if field != "session_id" {
                            session.fields[field] = value.clone();
                        }
                    }
                    session.updates += 1;
                    ("200 OK", json!({"ok": true}))
                }
                ("POST", "/api/session/update") => (
                    "404 Not Found",
                    json!({"error": "not_found", "detail": "session not loaded"}),
                ),
                ("POST", "/api/session/resume") => {
                    session.loaded = true;
                    (
                        "200 OK",
                        json!({"session_id": "s1", "agent": "demo", "workspace": "/fixture"}),
                    )
                }
                _ => (
                    "500 Internal Server Error",
                    json!({"detail": "unexpected request"}),
                ),
            };
            session.requests.push(Request {
                method: method.into(),
                path: path.into(),
                body,
            });
            reply
        };
        if send_json_with_status(&mut stream, status, &reply.to_string())
            .await
            .is_err()
        {
            break;
        }
    }
}

struct Gateway {
    home: PathBuf,
    port: u16,
    session: Arc<Mutex<Session>>,
}

impl Gateway {
    async fn start(tag: &str) -> Self {
        let session = Arc::new(Mutex::new(Session::new(true)));
        let (home, port) = start_fake_gateway(
            "wing-update-effort",
            tag,
            session.clone(),
            |stream, state| {
                state.lock().unwrap().connections += 1;
                serve(stream, state)
            },
        )
        .await;
        Self {
            home,
            port,
            session,
        }
    }

    async fn assert_no_cli_traffic(&self, args: &[&str]) {
        // A response on this connection means the listener accepted earlier queued connections.
        let head = tokio::time::timeout(RUN_TIMEOUT, async {
            let mut stream = TcpStream::connect(("127.0.0.1", self.port)).await.unwrap();
            let request = format!("GET {ACCEPT_FENCE} HTTP/1.1\r\nHost: localhost\r\n\r\n");
            stream.write_all(request.as_bytes()).await.unwrap();
            read_head(&mut stream, &mut Vec::new()).await.unwrap()
        })
        .await
        .expect("accept fence timed out");
        assert!(head.starts_with("HTTP/1.1 200 OK"), "{head}");
        let session = self.session.lock().unwrap();
        assert_eq!(
            session.connections, 1,
            "{args:?}: only the test fence may connect"
        );
        assert!(
            session.requests.is_empty(),
            "{args:?}: {:?}",
            session.requests
        );
    }

    fn reset(&self, loaded: bool) {
        *self.session.lock().unwrap() = Session::new(loaded);
    }
}

impl Drop for Gateway {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.home);
    }
}

async fn run(args: &[&str], home: &Path) -> (Option<i32>, String, String) {
    let mut child = wing_command(args, home);
    child
        .env_clear()
        .env("HOME", home)
        .env("WING_HOME", home)
        .env("WING_GATEWAY_CMD", home.join("launcher"))
        .current_dir(home);
    let output = tokio::time::timeout(RUN_TIMEOUT, child.output())
        .await
        .unwrap_or_else(|_| panic!("wing {args:?} timed out"))
        .unwrap();
    (
        output.status.code(),
        String::from_utf8(output.stdout).unwrap(),
        String::from_utf8(output.stderr).unwrap(),
    )
}

fn assert_invalid(args: &[&str], code: Option<i32>, stdout: &str, stderr: &str) {
    assert_eq!(code, Some(2), "{args:?}: {stdout:?}, {stderr:?}");
    assert!(stdout.is_empty(), "{args:?}: {stdout:?}");
    for fragment in ["--effort", "possible values: low, medium, high, xhigh, max"] {
        assert!(stderr.contains(fragment), "{args:?}: {stderr:?}");
    }
}

#[tokio::test]
async fn invalid_effort_rejects_the_whole_update_before_network_io() {
    let gateway = Gateway::start("invalid").await;
    for value in INVALID {
        let joined = format!("--effort={value}");
        for mode in MODES {
            gateway.reset(mode.loaded);
            let args = mode.args(Some(value), &joined);
            let (code, stdout, stderr) = run(&args, &gateway.home).await;
            assert_invalid(&args, code, &stdout, &stderr);
            gateway.assert_no_cli_traffic(&args).await;
            let session = gateway.session.lock().unwrap();
            assert_eq!(session.loaded, mode.loaded, "{args:?}");
            assert_eq!(session.updates, 0, "{args:?}");
            assert_eq!(session.fields, original_fields(), "{args:?}");
        }
    }
}

#[tokio::test]
async fn valid_or_omitted_effort_preserves_partial_updates_and_404_replay() {
    let gateway = Gateway::start("valid").await;
    for value in EFFORTS.into_iter().map(Some).chain([None]) {
        let joined = format!("--effort={}", value.unwrap_or_default());
        for mode in MODES {
            gateway.reset(mode.loaded);
            let args = mode.args(value, &joined);
            let (code, stdout, stderr) = run(&args, &gateway.home).await;
            assert_eq!(code, Some(0), "{args:?}: {stderr:?}");
            assert!(stderr.is_empty(), "{args:?}: {stderr:?}");

            let mut fields = serde_json::Map::new();
            let mut applied = Vec::new();
            if !mode.loaded || value.is_none() {
                fields.insert("title".into(), json!("next"));
                applied.push(("title", "next"));
            }
            if !mode.loaded {
                fields.insert("thinking".into(), json!(false));
                applied.push(("thinking", "false"));
            }
            if let Some(value) = value {
                fields.insert("reasoning_effort".into(), json!(value));
                applied.push(("reasoning_effort", value));
            }
            let mut expected_fields = original_fields();
            for (key, value) in &fields {
                expected_fields[key] = value.clone();
            }
            fields.insert("session_id".into(), json!("s1"));
            let expected_update = Value::Object(fields);
            let session = gateway.session.lock().unwrap();
            assert!(session.loaded, "{args:?}");
            assert_eq!(session.updates, 1, "{args:?}");
            assert_eq!(session.fields, expected_fields, "{args:?}");
            let requests = &session.requests;
            let actual: Vec<_> = requests
                .iter()
                .map(|request| {
                    let body = if request.body.is_empty() {
                        Value::Null
                    } else {
                        serde_json::from_slice(&request.body).unwrap()
                    };
                    (request.method.as_str(), request.path.as_str(), body)
                })
                .collect();
            let update = ("POST", "/api/session/update", expected_update);
            let mut expected = vec![("GET", "/api/health", Value::Null), update.clone()];
            if !mode.loaded {
                expected.extend([
                    ("POST", "/api/session/resume", json!({"session_id": "s1"})),
                    update,
                ]);
            }
            assert_eq!(actual, expected, "{args:?}");
            if !mode.loaded {
                assert_eq!(requests[1].body, requests[3].body, "{args:?}");
            }
            if mode.json {
                assert_eq!(stdout.lines().count(), 1, "{args:?}: {stdout:?}");
                let applied: Vec<_> = applied
                    .iter()
                    .map(|(field, value)| json!({"field": field, "value": value}))
                    .collect();
                assert_eq!(
                    serde_json::from_str::<Value>(&stdout).unwrap(),
                    json!({"ok": true, "session_id": "s1", "applied": applied}),
                    "{args:?}",
                );
            } else {
                let mut expected = vec![("session_id", "s1")];
                expected.extend(applied);
                let lines: Vec<_> = stdout
                    .lines()
                    .map(|line| {
                        let (field, value) = line.split_once(':').unwrap();
                        (field, value.trim_start())
                    })
                    .collect();
                assert_eq!(lines, expected, "{args:?}");
            }
        }
    }
}

#[tokio::test]
async fn help_empty_update_and_template_note_keep_their_contracts() {
    let gateway = Gateway::start("help").await;
    let (code, help, stderr) = run(&["update", "--help"], &gateway.home).await;
    assert_eq!(code, Some(0), "{stderr}");
    assert!(stderr.is_empty(), "{stderr}");
    for fragment in [
        "--effort",
        "Omit to leave the field out",
        "possible values: low, medium, high, xhigh, max",
    ] {
        assert!(help.contains(fragment), "{help}");
    }
    let (code, stdout, stderr) = run(&["update", "s1"], &gateway.home).await;
    assert_eq!(code, Some(1), "{stderr}");
    assert!(stdout.is_empty(), "{stdout}");
    assert!(stderr.contains("no update fields given"), "{stderr}");
    gateway
        .assert_no_cli_traffic(&["update --help", "update s1"])
        .await;

    let (code, stdout, stderr) = run(
        &["update", "s1", "--agent", "demo", "--json"],
        &gateway.home,
    )
    .await;
    assert_eq!(code, Some(0), "{stderr}");
    let receipt: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(
        receipt["applied"],
        json!([{"field": "agent", "value": "demo"}])
    );
    let note = receipt["notes"][0].as_str().unwrap();
    assert!(
        note.contains("thinking / reasoning_effort / yolo follow the new template"),
        "{note}"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn invalid_effort_does_not_launch_an_unavailable_gateway() {
    use std::os::unix::fs::PermissionsExt;

    let gateway = Gateway::start("autostart").await;
    let socket = tokio::net::TcpSocket::new_v4().unwrap();
    socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let port = socket.local_addr().unwrap().port();
    std::fs::write(
        gateway.home.join("core/config.yaml"),
        format!("gateway:\n  host: 127.0.0.1\n  port: {port}\n"),
    )
    .unwrap();
    let launcher = gateway.home.join("launcher");
    let marker = gateway.home.join("launched");
    std::fs::write(
        &launcher,
        "#!/bin/sh\nprintf 'started\\n' > \"$WING_HOME/launched\"\nexit 1\n",
    )
    .unwrap();
    std::fs::set_permissions(&launcher, std::fs::Permissions::from_mode(0o700)).unwrap();

    for args in [
        ["update", "s1", "--effort", "hihg"].as_slice(),
        ["update", "s1", "--effort=", "--json"].as_slice(),
    ] {
        let (code, stdout, stderr) = run(args, &gateway.home).await;
        assert_invalid(args, code, &stdout, &stderr);
        assert!(!marker.exists(), "{args:?} started the gateway");
    }
    let (code, stdout, stderr) = run(&["update", "s1", "--effort", "high"], &gateway.home).await;
    assert_eq!(code, Some(1), "{stderr}");
    assert!(stdout.is_empty(), "{stdout}");
    assert_eq!(std::fs::read_to_string(marker).unwrap(), "started\n");
}
