use async_trait::async_trait;
use futures_util::{SinkExt, StreamExt};
use tokio::{
    net::{TcpListener, TcpStream},
    sync::mpsc,
    time::timeout,
};
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, tungstenite::Message};

use super::*;
use crate::{
    boundary::{
        CancellationToken,
        event::{ConnectionRegistry, EventSubscription},
        message::InboundMessage,
        session::{SessionPort, SessionSubscription},
    },
    platform::{self, ws},
};

fn request(id: &str, data: &str) -> String {
    format!(r#"{{"session_id":"parse","request_id":"{id}","content":"ok","unknown":{data}}}"#)
}

#[test]
fn ws_wire_distinguishes_runtime_failures_from_earlier_json_syntax_errors() {
    let over = "7".repeat(4301);
    for data in [
        format!("[{over},?]"),
        format!("-{over}.x"),
        format!("[{over}e+]"),
    ] {
        assert!(matches!(
            decode(&request("id", &data), false),
            Inbound::RuntimeLimit("WebSocket JSON integer conversion limit exceeded")
        ));
    }
    let deep = format!("{}0{}", "[".repeat(9993), "]".repeat(9993));
    assert!(matches!(
        decode(&request("id", &deep), false),
        Inbound::RuntimeLimit("WebSocket JSON nesting depth limit exceeded")
    ));
    for data in [
        format!("[?,{over}]"),
        format!("0{over}"),
        format!("null}}{over}"),
    ] {
        assert!(matches!(
            decode(&request("id", &data), false),
            Inbound::Malformed
        ));
    }
    let text = request(
        "id",
        &format!("[{over}.0,1e-{over},NaN,Infinity,-Infinity]"),
    );
    let Inbound::Request {
        request,
        valid_content,
    } = decode(&text, false)
    else {
        panic!("invalid request")
    };
    assert!(valid_content);
    assert_eq!(request.content, "ok");
    let tool = format!(
        r#"{{"call_id":"tool","result":"ok","\ud800":0,"ignored":{}}}"#,
        &over[..4300]
    );
    assert!(matches!(decode(&tool, true), Inbound::ToolResult(result) if result.call_id == "tool"));
}

#[test]
fn ws_wire_compact_measurement_matches_charged_frames() {
    let fields = json!({"type":"session_list_changed","upsert":["\u{7f}é🌱\\\n\""]});
    let document = fields.as_object().unwrap().clone();
    let size = crate::boundary::json::compact_len(&document).unwrap();
    let frames = event_frames(&Payload::Document(document), SOFT_FRAME_BYTES).unwrap();
    assert_eq!(frames.bytes, size);
    assert_eq!(frames.texts.len(), 1);
    assert!(frames.texts[0].contains("\u{7f}\\u00e9\\ud83c\\udf31"));
}

#[test]
fn chunk_envelopes_fit_across_decimal_count_boundaries() {
    let text = r#"\"é🌱"#.repeat(400);
    let fields = Document::from_iter([
        ("type".into(), "esc\"apeé".into()),
        ("value".into(), text.clone().into()),
    ]);
    let frames = encode(&Payload::Document(fields), 160).unwrap();
    assert!(frames.len() > 100);
    let mut body = String::new();
    for (index, frame) in frames.iter().enumerate() {
        assert!(frame.len() <= 160);
        let chunk: Value = serde_json::from_str(frame).unwrap();
        assert_eq!(chunk["index"], index);
        assert_eq!(chunk["count"], frames.len());
        assert_eq!(chunk["of_type"], "esc\"apeé");
        body.push_str(chunk["data"].as_str().unwrap());
    }
    assert_eq!(serde_json::from_str::<Value>(&body).unwrap()["value"], text);
}

struct Receiver(mpsc::UnboundedSender<String>);

#[async_trait]
impl SessionPort for Receiver {
    async fn post(&self, message: InboundMessage, _: &CancellationToken) -> Result<()> {
        self.0.send(message.context.request_id).unwrap();
        Ok(())
    }

    async fn interrupt(&self, _: &str, _: &CancellationToken) -> Result<()> {
        unreachable!()
    }

    async fn subscribe(
        &self,
        _: SessionSubscription,
        _: CancellationToken,
    ) -> Result<EventSubscription> {
        unreachable!()
    }
}

const WAIT: std::time::Duration = std::time::Duration::from_secs(5);
type Peer = WebSocketStream<MaybeTlsStream<TcpStream>>;

async fn peer(address: std::net::SocketAddr, client: &str) -> Peer {
    let url = format!("ws://{address}/ws?client_id={client}");
    let (mut socket, _) = timeout(WAIT, tokio_tungstenite::connect_async(url))
        .await
        .unwrap()
        .unwrap();
    let hello = socket.next().await.unwrap().unwrap();
    let hello: Value = serde_json::from_str(hello.to_text().unwrap()).unwrap();
    assert_eq!(hello["client_id"], client);
    socket
}

#[tokio::test]
async fn ws_wire_runtime_decode_failure_retires_only_its_tcp_identity() {
    let (send, mut receipts) = mpsc::unbounded_channel();
    let (router, registry) = ws::new(ws::Dependencies {
        authenticate: Arc::new(|_, _| Ok(false)),
        sessions: Some(Arc::new(Receiver(send))),
        tool_hosts: None,
    });
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let address = listener.local_addr().unwrap();
    let stop = CancellationToken::new();
    let server = tokio::spawn(platform::serve(listener, router, stop.clone()));
    let mut healthy = peer(address, "healthy").await;
    let unknown = format!("{}0{}", "[".repeat(9992), "]".repeat(9992));
    let oversized = format!("[{unknown}]");
    let mut original = peer(address, "reuse").await;
    for (index, fatal) in [oversized, "7".repeat(4301)].into_iter().enumerate() {
        let old_key = registry.lookup("reuse").unwrap().key;
        let malformed = request("malformed", &format!("[?,{fatal}]"));
        original
            .send(Message::Text(malformed.into()))
            .await
            .unwrap();
        original
            .send(Message::Text(request("accepted", &unknown).into()))
            .await
            .unwrap();
        assert_eq!(
            timeout(WAIT, receipts.recv()).await.unwrap().as_deref(),
            Some("accepted")
        );
        original
            .send(Message::Text(request("fatal", &fatal).into()))
            .await
            .unwrap();
        let end = timeout(WAIT, original.next()).await.unwrap();
        assert!(
            end.as_ref().is_none_or(std::result::Result::is_err),
            "{end:?}"
        );
        assert!(registry.lookup("reuse").is_err());
        healthy
            .send(Message::Text(request("unaffected", "0").into()))
            .await
            .unwrap();
        assert_eq!(
            timeout(WAIT, receipts.recv()).await.unwrap().as_deref(),
            Some("unaffected")
        );
        original = peer(address, "reuse").await;
        assert_ne!(registry.lookup("reuse").unwrap().key, old_key, "{index}");
    }
    assert!(receipts.try_recv().is_err());
    original.close(None).await.unwrap();
    healthy.close(None).await.unwrap();
    stop.cancel();
    timeout(WAIT, server).await.unwrap().unwrap().unwrap();
}
