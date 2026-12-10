//! Check the real binary's interactive gateway handshake before terminal setup.

use std::sync::{Arc, Mutex};

use tokio::io::AsyncWriteExt;
use tokio::net::TcpStream;

mod common;

use common::e2e::{
    read_request, request_path, run_wing, send_connected, send_json, start_fake_gateway,
    upgrade_websocket, wait_for_ws_disconnect,
};

type Requests = Arc<Mutex<Vec<String>>>;

async fn handle_connection(mut stream: TcpStream, requests: Requests) {
    let mut buffer = Vec::new();
    while let Some((head, body)) = read_request(&mut stream, &mut buffer).await {
        let path = request_path(&head);
        requests.lock().unwrap().push(path.to_owned());
        let response = match path {
            "/ws" => {
                let mut ws = upgrade_websocket(stream, &head).await.unwrap();
                send_connected(&mut ws, "tui-draft-test").await.unwrap();
                wait_for_ws_disconnect(ws).await;
                return;
            }
            "/api/health" => {
                r#"{"service":"wing-gateway","status":"ok","version":"test","uptime":1}"#
            }
            "/api/settings/status" => {
                r#"{"valid":true,"setup_mode":false,"fingerprint":"fixture","problems":[]}"#
            }
            "/api/agent/resolve" => {
                assert!(head.starts_with("POST "));
                assert_eq!(
                    serde_json::from_slice::<serde_json::Value>(&body).unwrap(),
                    serde_json::json!({"workspace": std::env::current_dir().unwrap()})
                );
                // A resolve error ends interactive startup before it touches the tty.
                let error = r#"{"error":"bad_request","detail":"fixture resolve rejected"}"#;
                let response = format!(
                    "HTTP/1.1 400 Bad Request\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{error}",
                    error.len()
                );
                stream.write_all(response.as_bytes()).await.unwrap();
                return;
            }
            _ => panic!("unexpected request: {path}"),
        };
        if send_json(&mut stream, response).await.is_err() {
            return;
        }
    }
}

#[tokio::test]
async fn interactive_tui_resolves_after_connecting_and_before_any_session_request() {
    let requests = Requests::default();
    let (home, _) = start_fake_gateway(
        "wing-tui-draft",
        "startup",
        requests.clone(),
        handle_connection,
    )
    .await;
    let (code, stdout, stderr) = run_wing(&[], &home).await;
    std::fs::remove_dir_all(home).unwrap();

    assert_eq!(code, 1, "{stderr}");
    assert!(stdout.is_empty(), "{stdout:?}");
    assert!(stderr.contains("resolve agent configuration"), "{stderr}");
    assert!(stderr.contains("fixture resolve rejected"), "{stderr}");
    let requests = requests.lock().unwrap();
    let ws = requests.iter().position(|path| path == "/ws").unwrap();
    assert_eq!(requests[ws + 1..], ["/api/agent/resolve"]);
    assert!(
        !requests
            .iter()
            .any(|path| path.starts_with("/api/session/")),
        "{requests:?}"
    );
}
