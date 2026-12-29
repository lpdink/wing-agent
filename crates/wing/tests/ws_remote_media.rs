//! Exercise the SDK host and both tool result decoders against the Go wire sample.

use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio_tungstenite::tungstenite::Message;
use wing::protocol::{SessionMessage, WingEvent};
use wing_api_client::models::ToolImage;
use wing_api_client::tool_host::{ToolHost, ToolOutput, ToolSpec};

#[allow(dead_code)]
#[path = "common/e2e.rs"]
mod e2e;

const FRAMES: &str = include_str!("fixtures/wire_remote_media.jsonl");

#[tokio::test]
async fn sdk_serves_go_request_and_matches_accepted_image_reply() {
    use std::io::Read as _;

    let (mut log, writer) = std::io::pipe().unwrap();
    let subscriber = tracing_subscriber::fmt()
        .with_ansi(false)
        .with_max_level(tracing::Level::WARN)
        .with_writer(move || writer.try_clone().unwrap())
        .finish();
    let guard = tracing::subscriber::set_default(subscriber);
    let mut frames = FRAMES.lines();
    let request = frames.next().unwrap();
    let reply: Value = serde_json::from_str(frames.next().unwrap()).unwrap();
    let media: Vec<ToolImage> = serde_json::from_value(reply["media"].clone()).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("ws://{}/ws", listener.local_addr().unwrap());
    let gateway = async {
        let (stream, _) = listener.accept().await.unwrap();
        let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
        e2e::send_connected(&mut ws, "camera").await.unwrap();
        let (mut http, _) = listener.accept().await.unwrap();
        let (head, body) = e2e::read_request(&mut http, &mut Vec::new()).await.unwrap();
        assert_eq!(e2e::request_path(&head), "/api/tools/register");
        assert_eq!(e2e::header_value(&head, "x-client-id"), Some("camera"));
        let registration: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(registration["tools"][0]["name"], "Capture");
        assert_eq!(registration["tools"][1]["name"], "Label");
        e2e::send_json(
            &mut http,
            r#"{"ok":true,"registered":["camera.Capture","camera.Label"]}"#,
        )
        .await
        .unwrap();
        ws.send(Message::Text(request.into())).await.unwrap();
        let response = ws.next().await.unwrap().unwrap().into_text().unwrap();
        assert_eq!(serde_json::from_str::<Value>(&response).unwrap(), reply);
        for frame in [
            json!({"type":"notice", "message":"unrelated"}),
            json!({"type":"error", "message":"call_id required", "data":"private"}),
        ] {
            ws.send(Message::Text(frame.to_string().into()))
                .await
                .unwrap();
        }
        // A subsequent plain success or failure must not inherit diagnostic images.
        for (id, failed, text) in [("ok", false, "ready"), ("err", true, "offline")] {
            let call = json!({"type":"tool_call_request", "call_id":id,
                "name":"Label", "arguments":{"offline":failed}});
            ws.send(Message::Text(call.to_string().into()))
                .await
                .unwrap();
            let response = ws.next().await.unwrap().unwrap().into_text().unwrap();
            assert_eq!(
                serde_json::from_str::<Value>(&response).unwrap(),
                json!({
                    "type":"tool_call_result", "call_id":id, "result":text, "is_error":failed,
                })
            );
        }
        ws.close(None).await.unwrap();
    };
    let host = async {
        ToolHost::builder("camera", url)
            .tool_output(
                ToolSpec::new("Capture", "take screenshot").param(
                    "screen",
                    "integer",
                    "screen index",
                ),
                move |args| {
                    assert_eq!(args["screen"], 2);
                    let media = media.clone();
                    async move {
                        ToolOutput {
                            result: "partial".into(),
                            is_error: true,
                            media,
                        }
                    }
                },
            )
            .tool(
                ToolSpec::new("Label", "check status").param("offline", "boolean", "status"),
                |args| {
                    Box::pin(async move {
                        if args["offline"] == true {
                            Err("offline".into())
                        } else {
                            Ok("ready".into())
                        }
                    })
                },
            )
            .build()
            .await
            .unwrap()
            .run()
            .await
            .unwrap();
    };
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        tokio::join!(gateway, host);
    })
    .await
    .unwrap();
    drop(guard);
    let mut warnings = String::new();
    log.read_to_string(&mut warnings).unwrap();
    assert_eq!(
        warnings.matches("call_id required").count(),
        1,
        "{warnings}"
    );
    assert!(!warnings.contains("private") && !warnings.contains("unrelated"));
}

#[test]
fn failure_image_replays_with_the_same_call_and_reference() {
    let mut frames = FRAMES.lines().skip(2);
    let WingEvent::ToolCallResult {
        tool_call_id,
        tool_media,
        tool_result,
        tool_success,
        ..
    } = serde_json::from_str(frames.next().unwrap()).unwrap()
    else {
        panic!("missing result")
    };
    let history =
        SessionMessage::from_json(&serde_json::from_str(frames.next().unwrap()).unwrap()).unwrap();
    assert_eq!(history.tool_call_id.as_ref(), Some(&tool_call_id));
    assert_eq!(history.tool_success, Some(false));
    assert!(!tool_success);
    assert_eq!(history.content, tool_result);
    assert_eq!(history.media, tool_media);
    assert_eq!(tool_media.len(), 1);
    let image = &tool_media[0];
    assert_eq!((image.width, image.height, image.bytes), (3, 2, 78));
    assert!(image.name.is_none());
    assert!(wing::protocol::is_media_id(&image.id));
}
