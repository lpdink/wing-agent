//! Exercise a cached `/model` refresh through the real TUI and both apply routes.
#![cfg(unix)]

use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::net::TcpStream;
use tokio::sync::Notify;
use tokio_tungstenite::tungstenite::Message;
use wing::config::ThemePalette;
use wing::shared::panels::picker::ModelPanel;
use wing::ui::cells::model_picker::model_picker_lines;
use wing_api_client::models::ModelsResponse;

#[allow(dead_code)]
#[path = "common/e2e.rs"]
mod e2e;
#[allow(dead_code)]
#[path = "common/pty.rs"]
mod pty;

use e2e::{
    read_request, request_path, send_json, start_fake_gateway, upgrade_websocket, wing_command,
};
use pty::{openpty_pair, read_written, write_all};

const SESSION_ID: &str = "20260102-030405-a1b2c3d4";
const LIFECYCLE_WAIT: Duration = Duration::from_secs(10);
const INPUT_WAIT: Duration = Duration::from_secs(5);
const INITIAL: Catalog = &[("alpha", &["M-base", "T-goal"]), ("beta", &["B-other"])];
type Catalog = &'static [(&'static str, &'static [&'static str])];

struct Case {
    name: &'static str,
    catalog: Catalog,
    expected: &'static str,
    cancel: bool,
}

const BOTH_MOVE: Case = Case {
    name: "highlight and mark move",
    catalog: &[
        ("alpha", &["A-alt"]),
        ("beta", &["B-other", "M-base", "T-goal"]),
    ],
    expected: "T-goal",
    cancel: false,
};

const CASES: &[Case] = &[
    Case {
        name: "same page insertion",
        catalog: &[
            ("alpha", &["M-base", "X-extra", "T-goal"]),
            ("beta", &["B-other"]),
        ],
        expected: "T-goal",
        cancel: false,
    },
    Case {
        name: "highlight moves",
        catalog: &[("alpha", &["M-base"]), ("beta", &["B-other", "T-goal"])],
        expected: "T-goal",
        cancel: false,
    },
    Case {
        name: "active provider renamed and reordered",
        catalog: &[("beta", &["B-other"]), ("gamma", &["M-base", "T-goal"])],
        expected: "T-goal",
        cancel: false,
    },
    Case {
        name: "only current mark moves",
        catalog: &[
            ("alpha", &["A-alt", "T-goal"]),
            ("beta", &["B-other", "M-base"]),
        ],
        expected: "T-goal",
        cancel: false,
    },
    BOTH_MOVE,
    Case {
        name: "highlight deleted",
        catalog: &[("alpha", &["M-base"]), ("beta", &["B-other"])],
        expected: "M-base",
        cancel: false,
    },
    Case {
        name: "cancel after refresh",
        catalog: &[
            ("alpha", &["A-alt"]),
            ("beta", &["B-other", "M-base", "T-goal"]),
        ],
        expected: "T-goal",
        cancel: true,
    },
];

struct Gateway {
    resumed: bool,
    refreshed: Catalog,
    requests: Mutex<Vec<(String, Value)>>,
    allow_refresh: Notify,
    replay: Notify,
    applied: Notify,
}

fn catalog_json(catalog: Catalog, refreshed: bool) -> Value {
    json!({"providers": catalog.iter().map(|(provider, ids)| json!({
        "provider": provider,
        "models": ids.iter().map(|id| {
            let mut model = json!({"id": id, "name": id});
            if refreshed {
                // The fresh label signals that the second response reached the visible picker.
                model["display_name"] = json!(format!("fresh {id}"));
            }
            model
        }).collect::<Vec<_>>(),
    })).collect::<Vec<_>>()})
}

fn snapshot() -> Value {
    let mut snapshot = include_str!("fixtures/wire_events.jsonl")
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .find(|event| event["type"] == "sync_session")
        .unwrap();
    let event = snapshot.as_object_mut().unwrap();
    for field in [
        "messages",
        "events",
        "uncommitted_tools",
        "pending_user_messages",
    ] {
        event.insert(field.into(), json!([]));
    }
    for field in ["uncommitted", "turn_started_at", "usage", "draft"] {
        event.remove(field);
    }
    snapshot["status"] = json!("idle");
    snapshot["tool_execution_timings"] = json!({});
    snapshot["agent"] = json!({
        "model_name": "M-base", "model_id": "M-base", "provider_name": "alpha",
        "model_display_name": "ResumedFixtureModel",
    });
    snapshot
}

async fn handle_connection(mut stream: TcpStream, state: Arc<Gateway>) {
    let mut buffer = Vec::new();
    while let Some((head, body)) = read_request(&mut stream, &mut buffer).await {
        let path = request_path(&head);
        let body: Value = if body.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&body).unwrap()
        };
        let request_count = {
            let mut requests = state.requests.lock().unwrap();
            requests.push((path.to_owned(), body.clone()));
            requests.iter().filter(|(p, _)| p == path).count()
        };
        let response = match path {
            "/ws" => {
                let mut ws = upgrade_websocket(stream, &head).await.unwrap();
                let mut connected = json!({"type":"connected","client_id":"model-refresh-test"});
                if state.resumed {
                    connected["session_list_watch"] = json!(1);
                    connected["session_list_token"] = json!("fixture-token");
                }
                ws.send(Message::Text(connected.to_string().into()))
                    .await
                    .unwrap();
                loop {
                    tokio::select! {
                        _ = state.replay.notified() => {
                            ws.send(Message::Text(snapshot().to_string().into())).await.unwrap();
                        }
                        message = ws.next() => {
                            if !matches!(message, Some(Ok(message)) if !message.is_close()) {
                                return;
                            }
                        }
                    }
                }
            }
            "/api/health" => {
                json!({"service":"wing-gateway","status":"ok","version":"test","uptime":1})
            }
            "/api/settings/status" => {
                json!({"valid":true,"setup_mode":false,"fingerprint":"fixture","problems":[]})
            }
            "/api/commands" => json!({"commands":[]}),
            "/api/agent/resolve" => {
                let mut resolved: Value = serde_json::from_str(include_str!(
                    "../../wing-api-client/tests/fixtures/resolved_agent_v2.json"
                ))
                .unwrap();
                let id = body["agent"]["model_id"].as_str().unwrap_or("M-base");
                resolved["model"] = json!(id);
                resolved["model_id"] = json!(id);
                resolved["provider_name"] = json!("alpha");
                resolved["model_display_name"] = json!("DraftFixtureModel");
                resolved
            }
            "/api/session/list/subscribe" => json!({
                "generation": body["generation"], "seq": 0,
                "sessions": [{"id":SESSION_ID, "name":"Fixture session", "status":"idle", "sort_time":1.0}],
            }),
            "/api/session/list" => json!({"sessions":[]}),
            "/api/session/resume" => json!({"session_id":SESSION_ID}),
            "/api/session/subscribe" => {
                if body["replay"] != false {
                    state.replay.notify_one();
                }
                json!({"ok":true})
            }
            "/api/session/info" => {
                let fixture: Value = serde_json::from_str(include_str!(
                    "../../wing-api-client/tests/fixtures/session_info_wire.json"
                ))
                .unwrap();
                let mut info: Value =
                    serde_json::from_str(fixture["info_response"].as_str().unwrap()).unwrap();
                info["model"] = json!("M-base");
                info["model_id"] = json!("M-base");
                info["provider_name"] = json!("alpha");
                info["model_display_name"] = json!("ResumedFixtureModel");
                info
            }
            "/api/session/update" | "/api/session/unsubscribe" => json!({"ok":true}),
            "/api/models" if request_count == 1 => catalog_json(INITIAL, false),
            "/api/models" if request_count == 2 => {
                state.allow_refresh.notified().await;
                catalog_json(state.refreshed, true)
            }
            _ => json!({"error": format!("unexpected request: {path}")}),
        };
        if send_json(&mut stream, &response.to_string()).await.is_err() {
            return;
        }
        if path == "/api/session/update" || (path == "/api/agent/resolve" && request_count > 1) {
            state.applied.notify_one();
        }
    }
}

struct TestHome(PathBuf);

impl Drop for TestHome {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn terminal(width: u16) -> (OwnedFd, OwnedFd) {
    let (master, slave) = openpty_pair();
    let size = libc::winsize {
        ws_row: 32,
        ws_col: width,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    unsafe {
        assert_eq!(libc::fcntl(master, libc::F_SETFD, libc::FD_CLOEXEC), 0);
        assert_eq!(libc::ioctl(slave, libc::TIOCSWINSZ, &size), 0);
        (OwnedFd::from_raw_fd(master), OwnedFd::from_raw_fd(slave))
    }
}

fn wait_for_text(master: &OwnedFd, marker: &str, budget: Duration) {
    let matches = |bytes: &[u8]| {
        bytes
            .windows(marker.len())
            .any(|window| window == marker.as_bytes())
    };
    let output = read_written(master.as_raw_fd(), budget, matches);
    assert!(
        matches(&output),
        "waiting for {marker:?}, output: {:?}",
        String::from_utf8_lossy(&output)
    );
}

async fn run_case(case: &'static Case, resumed: bool, width: u16, reselect: bool) -> Vec<Value> {
    let state = Arc::new(Gateway {
        resumed,
        refreshed: case.catalog,
        requests: Mutex::default(),
        allow_refresh: Notify::new(),
        replay: Notify::new(),
        applied: Notify::new(),
    });
    let (home, port) = start_fake_gateway(
        "wing-model-picker-refresh",
        &format!("{resumed}-{width}"),
        state.clone(),
        handle_connection,
    )
    .await;
    let home = TestHome(home);
    for dir in ["tui", "home", "workspace"] {
        std::fs::create_dir_all(home.0.join(dir)).unwrap();
    }
    std::fs::write(
        home.0.join("tui/config.yaml"),
        "rendering:\n  images: off\n",
    )
    .unwrap();
    let (master, slave) = terminal(width);
    let port = port.to_string();
    let mut command = wing_command(&["tui", "--host", "127.0.0.1", "--port", &port], &home.0);
    command
        .env_clear()
        .env("TERM", "xterm-256color")
        .env("HOME", home.0.join("home"))
        .env("WING_HOME", &home.0)
        .current_dir(home.0.join("workspace"));
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut child = command
        .stdin(slave.try_clone().unwrap())
        .stdout(slave.try_clone().unwrap())
        .stderr(slave)
        .spawn()
        .unwrap();
    let terminal_state = state.clone();
    let terminal_result = tokio::task::spawn_blocking(move || {
        let keys = |keys: &[u8]| write_all(master.as_raw_fd(), keys);
        wait_for_text(&master, "DraftFixtureModel", LIFECYCLE_WAIT);
        if resumed {
            keys(format!("/session {SESSION_ID}").as_bytes());
            wait_for_text(&master, "Fixture session", INPUT_WAIT);
            keys(b"\r");
            wait_for_text(&master, "wing [contract-ws]", INPUT_WAIT);
        }
        keys(b"/model\r");
        wait_for_text(&master, "T-goal", INPUT_WAIT);
        // CSI-u Escape can be followed immediately by the next command.
        keys(b"\x1b[27u/model\r");
        wait_for_text(&master, "T-goal", INPUT_WAIT);
        keys(b"\x1b[B");
        wait_for_text(&master, "❯ T-goal", INPUT_WAIT);
        terminal_state.allow_refresh.notify_one();
        wait_for_text(&master, "fresh ", INPUT_WAIT);
        if reselect {
            keys(b"\x1b[A");
            wait_for_text(&master, "❯ fresh M-base", INPUT_WAIT);
        }
        if case.cancel {
            keys(b"\x1b[27u\x1b[200~cancel-probe\x1b[201~");
            wait_for_text(&master, "cancel-probe", INPUT_WAIT);
        } else {
            keys(b"\r");
        }
        master
    })
    .await;
    let master = match terminal_result {
        Ok(result) => result,
        Err(error) => panic!(
            "resumed={resumed} width={width} {}: {error}; requests: {:?}",
            case.name,
            state.requests.lock().unwrap()
        ),
    };
    if !case.cancel {
        tokio::time::timeout(INPUT_WAIT, state.applied.notified())
            .await
            .unwrap();
    }
    let master = tokio::task::spawn_blocking(move || {
        write_all(master.as_raw_fd(), b"\x03\x03");
        wait_for_text(&master, "\x1b[?1049l", LIFECYCLE_WAIT);
        master
    })
    .await
    .unwrap();
    assert!(
        tokio::time::timeout(LIFECYCLE_WAIT, child.wait())
            .await
            .unwrap()
            .unwrap()
            .success()
    );
    drop(master);
    let requests = state.requests.lock().unwrap();
    let hits = |path| {
        requests
            .iter()
            .filter(move |(p, _)| p == path)
            .map(|(_, body)| body.clone())
    };
    assert_eq!(hits("/api/models").count(), 2);
    assert_eq!(
        hits("/api/session/resume").collect::<Vec<_>>(),
        if resumed {
            vec![json!({"session_id": SESSION_ID})]
        } else {
            vec![]
        }
    );
    assert_eq!(hits("/api/session/create").count(), 0);
    assert_eq!(hits("/api/session/send").count(), 0);
    let resolves = hits("/api/agent/resolve").collect::<Vec<_>>();
    assert!(resolves[0]["agent"]["model_id"].is_null(), "{resolves:?}");
    let updates = hits("/api/session/update").collect::<Vec<_>>();
    if resumed {
        assert_eq!(resolves.len(), 1, "{resolves:?}");
        assert!(
            updates.iter().all(|body| body["session_id"] == SESSION_ID),
            "{updates:?}"
        );
        updates
            .iter()
            .map(|body| body["model_id"].clone())
            .collect()
    } else {
        assert!(updates.is_empty(), "{updates:?}");
        resolves
            .iter()
            .skip(1)
            .map(|body| body["agent"]["model_id"].clone())
            .collect()
    }
}

#[tokio::test]
async fn cached_model_selection_survives_catalog_refresh() {
    let mut mismatches = Vec::new();
    for case in CASES {
        for resumed in [false, true] {
            for width in [56, 100] {
                let applied = run_case(case, resumed, width, false).await;
                let expected = if case.cancel {
                    vec![]
                } else {
                    vec![json!(case.expected)]
                };
                if applied != expected {
                    mismatches.push(format!(
                        "{} (resumed={resumed}, width={width}): applied={applied:?}, expected {expected:?}",
                        case.name
                    ));
                }
            }
        }
    }
    assert!(
        mismatches.is_empty(),
        "{} / 28 cases differed:\n{}",
        mismatches.len(),
        mismatches.join("\n")
    );
    assert_eq!(
        run_case(&BOTH_MOVE, true, 100, true).await,
        vec![json!("M-base")]
    );
}

#[test]
fn refreshed_picker_renders_the_highlight_and_current_model_on_distinct_rows() {
    let initial: ModelsResponse = serde_json::from_value(catalog_json(INITIAL, false)).unwrap();
    let refreshed: ModelsResponse =
        serde_json::from_value(catalog_json(BOTH_MOVE.catalog, false)).unwrap();
    let mut panel = ModelPanel::new(initial.providers, Some("M-base"));
    panel.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
    panel.set_sources(refreshed.providers);

    assert_eq!(panel.provider(), "beta");
    assert_eq!(panel.current_mark(), Some(("M-base", "beta")));
    assert_eq!(panel.cursor(), 2);
    for width in [56, 100] {
        let rows: Vec<_> = model_picker_lines(&panel, width, &ThemePalette::default())
            .into_iter()
            .map(|line| {
                line.spans
                    .into_iter()
                    .map(|span| span.content)
                    .collect::<String>()
            })
            .collect();
        let marked_rows: Vec<_> = rows
            .iter()
            .filter(|line| line.contains('●') && !line.contains("Model"))
            .collect();
        assert_eq!(marked_rows.len(), 1, "{rows:?}");
        assert!(marked_rows[0].contains("M-base"), "{rows:?}");
        assert!(
            rows.iter()
                .any(|line| line.contains("❯ T-goal") && !line.contains('●')),
            "{rows:?}"
        );
    }
}
