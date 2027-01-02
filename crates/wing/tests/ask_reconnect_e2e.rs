//! Real TUI reply after a fake gateway disconnects and replays the ask.

#![cfg(unix)]

use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::path::PathBuf;
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::net::TcpStream;
use tokio::sync::mpsc;
use tokio::time::timeout;
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::Message;

mod common;

use common::e2e::{
    read_request, request_path, send_json, start_fake_gateway, upgrade_websocket, wing_command,
};
use common::pty::{openpty_pair, read_written, write_all};

const SESSION: &str = "20261010-010203-ddec0085";
const CALL: &str = "tc-reconnect-ask";
const DEADLINE: Duration = Duration::from_secs(12);
const NO_REPLY_WINDOW: Duration = Duration::from_millis(150);
const RESOLVED: &str = include_str!("../../wing-api-client/tests/fixtures/resolved_agent_v2.json");

type Socket = WebSocketStream<TcpStream>;

#[derive(Clone)]
struct Gateway {
    sockets: mpsc::UnboundedSender<Socket>,
    subscriptions: mpsc::UnboundedSender<Value>,
}

async fn serve(mut stream: TcpStream, gateway: Gateway) {
    let mut buffer = Vec::new();
    while let Some((head, body)) = read_request(&mut stream, &mut buffer).await {
        let path = request_path(&head);
        let response = match path {
            "/ws" => {
                let mut ws = upgrade_websocket(stream, &head).await.unwrap();
                send_frame(
                    &mut ws,
                    json!({
                        "type": "connected", "client_id": "ask-test",
                        "session_list_watch": 1, "session_list_token": "fixture"
                    }),
                )
                .await;
                let _ = gateway.sockets.send(ws);
                return;
            }
            "/api/health" => {
                json!({"service": "wing-gateway", "status": "ok", "version": "test", "uptime": 1})
            }
            "/api/settings/status" => {
                json!({"valid": true, "setup_mode": false, "problems": [], "fingerprint": "test"})
            }
            "/api/agent/resolve" => serde_json::from_str(RESOLVED).unwrap(),
            "/api/commands" => json!({"commands": []}),
            "/api/session/resume" => json!({"session_id": SESSION}),
            "/api/session/subscribe" => json!({"ok": true}),
            "/api/session/info" => json!({
                "resolved": serde_json::from_str::<Value>(RESOLVED).unwrap(),
                "total_tokens": 1, "context_stats": {"total_tokens": 1, "message_count": 1}
            }),
            "/api/session/list" | "/api/session/list/subscribe" => {
                let mut list = json!({"sessions": [{
                    "id": SESSION, "status": "waiting", "name": "Reconnect test session", "sort_time": 1.0,
                    "last_interaction": "2026-10-10T01:02:03"
                }]});
                if path.ends_with("/subscribe") {
                    let request: Value = serde_json::from_slice(&body).unwrap();
                    list["generation"] = request["generation"].clone();
                    list["seq"] = json!(0);
                }
                list
            }
            _ => panic!("unexpected request: {path}"),
        };
        if send_json(&mut stream, &response.to_string()).await.is_err() {
            return;
        }
        if path == "/api/session/subscribe" {
            let request = serde_json::from_slice(&body).unwrap();
            let _ = gateway.subscriptions.send(request);
        }
    }
}

async fn send_frame(ws: &mut Socket, value: Value) {
    ws.send(Message::Text(value.to_string().into()))
        .await
        .unwrap();
}

async fn next_frame(ws: &mut Socket) -> Value {
    loop {
        if let Message::Text(text) = ws.next().await.expect("open socket").unwrap() {
            return serde_json::from_str(&text).unwrap();
        }
    }
}

async fn receive<T>(channel: &mut mpsc::UnboundedReceiver<T>, stage: &str) -> T {
    timeout(DEADLINE, channel.recv())
        .await
        .expect(stage)
        .expect(stage)
}

fn ask(uuid: &str) -> Value {
    json!({
        "type": "ask", "uuid": uuid, "session_id": SESSION, "tool_call_id": CALL,
        "created_at": "2026-10-10T01:02:03", "request_id": "ask-fixture",
        "questions": [{"id": "notes", "header": "Notes", "question": "RECONNECTQUESTION"}]
    })
}

fn snapshot(message: &str, events: Vec<Value>) -> Value {
    json!({
        "type": "sync_session", "session_id": SESSION, "status": if events.is_empty() { "working" } else { "waiting" },
        "created_at": "2026-10-10T01:02:03", "request_id": "snapshot-fixture",
        "messages": [{"role": "user", "content": message}], "events": events, "pending_user_messages": []
    })
}

fn await_frame(master: RawFd, marker: &str) {
    let contains = |bytes: &[u8]| {
        bytes
            .windows(marker.len())
            .any(|part| part == marker.as_bytes())
    };
    let bytes = read_written(master, DEADLINE, contains);
    assert!(
        contains(&bytes),
        "waiting for {marker:?}: {:?}",
        String::from_utf8_lossy(&bytes)
    );
}

struct Home(PathBuf);

impl Drop for Home {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reconnect_keeps_only_the_same_round_editor_and_replies_once() {
    for (new_uuid, expected_reply) in [
        ("round-one", "Notes: KITE8PREZ5"),
        ("round-two", "Notes: Z"),
    ] {
        let (connections, mut sockets) = mpsc::unbounded_channel();
        let (subscriptions, mut subscribes) = mpsc::unbounded_channel();
        let (home, port) = start_fake_gateway(
            "wing-ask-reconnect",
            new_uuid,
            Gateway {
                sockets: connections,
                subscriptions,
            },
            serve,
        )
        .await;
        let home = Home(home);
        std::fs::create_dir(home.0.join("tui")).unwrap();
        std::fs::write(
            home.0.join("tui/config.yaml"),
            "rendering:\n  images: off\n",
        )
        .unwrap();
        let (master, slave) = openpty_pair();
        let (master, slave) =
            unsafe { (OwnedFd::from_raw_fd(master), OwnedFd::from_raw_fd(slave)) };
        unsafe {
            for fd in [&master, &slave] {
                assert_eq!(
                    libc::fcntl(fd.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC),
                    0
                );
            }
            let size = libc::winsize {
                ws_row: 36,
                ws_col: 110,
                ws_xpixel: 0,
                ws_ypixel: 0,
            };
            assert_eq!(libc::ioctl(slave.as_raw_fd(), libc::TIOCSWINSZ, &size), 0);
        }
        let mut command = wing_command(
            &["tui", "--host", "127.0.0.1", "--port", &port.to_string()],
            &home.0,
        );
        command
            .env_clear()
            .env("HOME", &home.0)
            .env("WING_HOME", &home.0)
            .env("TMPDIR", &home.0)
            .env("TERM", "xterm-256color")
            .env("LANG", "C.UTF-8")
            .env("TOKIO_WORKER_THREADS", "2")
            .current_dir(&home.0)
            .stdin(slave.try_clone().unwrap())
            .stdout(slave.try_clone().unwrap())
            .stderr(slave);
        unsafe {
            command.pre_exec(|| {
                if libc::setsid() < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let mut child = command.spawn().unwrap();
        drop(command);

        let mut ws = receive(&mut sockets, "initial websocket").await;
        let fd = master.as_raw_fd();
        await_frame(fd, "\x1b[?25h");
        write_all(
            fd,
            format!("\x1b[200~/session {SESSION}\x1b[201~").as_bytes(),
        );
        await_frame(fd, "Reconnect test session");
        write_all(fd, b"\r");
        let request = receive(&mut subscribes, "initial subscription").await;
        assert_eq!(request["session_id"], SESSION);
        assert!(request.get("replay").is_none_or(|replay| replay == true));
        send_frame(&mut ws, snapshot("111111111111111111", vec![])).await;
        send_frame(&mut ws, ask("round-one")).await;
        await_frame(fd, "RECONNECTQUESTION");
        write_all(fd, b"\x1b[200~KITE85\x1b[201~");
        await_frame(fd, "KITE85");
        write_all(fd, b"\x1b[D\x1b[200~PRE\x1b[201~");
        await_frame(fd, "PRE");
        assert!(timeout(NO_REPLY_WINDOW, next_frame(&mut ws)).await.is_err());
        ws.close(None).await.unwrap();
        drop(ws);
        await_frame(fd, "Reconnected!");

        let mut ws = receive(&mut sockets, "reconnected websocket").await;
        let request = receive(&mut subscribes, "replay subscription").await;
        assert_eq!(request["session_id"], SESSION);
        assert!(request.get("replay").is_none_or(|replay| replay == true));
        send_frame(&mut ws, snapshot("REPLACEMENTHISTORY", vec![ask(new_uuid)])).await;
        await_frame(fd, "REPLACEMENTHISTORY");
        assert!(timeout(NO_REPLY_WINDOW, next_frame(&mut ws)).await.is_err());
        write_all(fd, b"Z\r");
        await_frame(fd, "Submit your answers?");
        assert!(timeout(NO_REPLY_WINDOW, next_frame(&mut ws)).await.is_err());
        write_all(fd, b"\r");
        let reply = timeout(DEADLINE, next_frame(&mut ws))
            .await
            .expect("final reply");
        assert_eq!(reply["session_id"], SESSION);
        assert_eq!(reply["tool_call_id"], CALL);
        assert_eq!(reply["content"], expected_reply);
        assert!(timeout(NO_REPLY_WINDOW, next_frame(&mut ws)).await.is_err());
        assert!(
            subscribes.try_recv().is_err(),
            "unexpected extra subscription"
        );

        child.kill().await.unwrap();
    }
}
