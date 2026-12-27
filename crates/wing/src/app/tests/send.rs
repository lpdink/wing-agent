//! 发送链路（`runner::deliver_user_message` / `dispatch_send_message`）的组件测试：
//! 上传 → 引用 → 发送，以及失败契约。
//!
//! 进程内假网关：WS 端口用 `tokio-tungstenite::accept_async`（首帧发 `ConnectResponse`，
//! 之后原样收上行帧），HTTP 端口是手写的 HTTP/1.1 假服务（同 `wing-api-client` 单测的手法，
//! 零新依赖）。两个端口独立——`GatewayEndpoint` 的 `ws_url` / `http_base` 本来就分开。
//!
//! 这里测的是**线格式**：上传请求的路径 / 原始字节 / content-type，WS 帧里的 `media` 引用，
//! 以及任一步失败时"整条不发"。进生产的路径是 `dispatch_send_message`（后台任务 + 失败
//! 回执），测试按 `run_app` 的接线把回执喂回 `handle_fetch_result`。

mod intents;

use crate::protocol::SessionSnapshot;
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;

use futures_util::SinkExt;
use futures_util::StreamExt;
use tokio::io::AsyncReadExt;
use tokio::io::AsyncWriteExt;
use tokio::net::TcpListener;
use tokio::sync::{Notify, broadcast, mpsc};
use tokio_tungstenite::tungstenite::Message;

use super::support::*;
use crate::app::intent::FetchPayload;
use crate::app::intent::{FetchResult, SendOutcome};
use crate::app::transport::GatewayEndpoint;
use crate::app::transport::Transport;
use crate::app::transport::connect_transport;
use crate::ui::chat_view::Submission;
use crate::ui::toast::ToastKind;
use crate::util::image_compress::CompressedImage;

/// 一张伪造的压缩产物（上传链路不解析字节，内容任意）。
fn image(byte: u8, len: usize) -> CompressedImage {
    CompressedImage {
        bytes: vec![byte; len],
        width: 8,
        height: 8,
    }
}

/// 假网关收到的一次上传。
#[derive(Debug, Clone)]
struct Upload {
    path: String,
    content_type: Option<String>,
    body: Vec<u8>,
}

/// 上传端点的应答方式。
#[derive(Debug, Clone)]
enum UploadRoute {
    /// 200 + `{"ok":true,"media":{…}}`（`bytes` 回显请求体长度、`width/height` 固定 8）。
    Ok,
    /// 同 `Ok`，但每次应答先等 `delay_ms`（慢链路：把「后台发送不阻塞调用方」与
    /// 「两条快速提交保持顺序」的时序差做成确定性的）。
    OkDelayed {
        delay_ms: u64,
    },
    OkAfter(Arc<Notify>),
    /// 前 `after_ok` 次成功，之后按 `(status, body)` 失败。
    FailAfter {
        after_ok: usize,
        status: u16,
        body: &'static str,
    },
}

type PausedRoutes = Arc<Mutex<HashMap<String, Arc<Notify>>>>;
type SessionReplies = HashMap<&'static str, (u16, &'static str)>;

/// 进程内假网关（WS + HTTP 两个临时端口）。
struct FakeGateway {
    ws_url: String,
    http_base: String,
    frames: Arc<Mutex<Vec<String>>>,
    events: broadcast::Sender<Message>,
    session_requests: Arc<Mutex<Vec<(String, serde_json::Value)>>>,
    request_paths: Arc<Mutex<Vec<String>>>,
    paused_routes: PausedRoutes,
    uploads: Arc<Mutex<Vec<Upload>>>,
    route: Arc<Mutex<UploadRoute>>,
}

impl FakeGateway {
    async fn start() -> Self {
        Self::start_with_replies(HashMap::new()).await
    }

    async fn start_with_replies(replies: SessionReplies) -> Self {
        Self::start_with_session_handler(move |target, _| {
            Some(replies.get(target).map_or_else(
                || (500, r#"{"error":"unexpected endpoint"}"#.to_owned()),
                |(status, payload)| (*status, (*payload).to_owned()),
            ))
        })
        .await
    }

    async fn start_with_session_handler(
        reply: impl Fn(&str, &serde_json::Value) -> Option<(u16, String)> + Send + Sync + 'static,
    ) -> Self {
        let frames: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let (events, _) = broadcast::channel::<Message>(16);
        let session_requests = Arc::new(Mutex::new(Vec::new()));
        let request_paths = Arc::new(Mutex::new(Vec::new()));
        let paused_routes = PausedRoutes::default();
        let uploads: Arc<Mutex<Vec<Upload>>> = Arc::new(Mutex::new(Vec::new()));
        let route = Arc::new(Mutex::new(UploadRoute::Ok));

        // ---- WS ----
        let ws_listener = TcpListener::bind("127.0.0.1:0").await.expect("bind ws");
        let ws_url = format!("ws://{}/ws", ws_listener.local_addr().unwrap());
        {
            let sink = Arc::clone(&frames);
            let events = events.clone();
            tokio::spawn(async move {
                while let Ok((stream, _)) = ws_listener.accept().await {
                    let sink = Arc::clone(&sink);
                    let mut incoming_events = events.subscribe();
                    tokio::spawn(async move {
                        let Ok(mut ws) = tokio_tungstenite::accept_async(stream).await else {
                            return;
                        };
                        // 握手：第一条出站帧必须是 ConnectResponse。
                        let hello = r#"{"type":"connected","client_id":"fake-gw"}"#;
                        if ws.send(Message::Text(hello.into())).await.is_err() {
                            return;
                        }
                        loop {
                            tokio::select! {
                                incoming = ws.next() => {
                                    let Some(Ok(message)) = incoming else { break };
                                    if let Message::Text(text) = message {
                                        sink.lock().expect("frames").push(text.to_string());
                                    }
                                }
                                frame = incoming_events.recv() => {
                                    let Ok(frame) = frame else { break };
                                    let close = frame.is_close();
                                    if ws.send(frame).await.is_err() || close {
                                        break;
                                    }
                                }
                            }
                        }
                    });
                }
            });
        }

        // ---- HTTP ----
        let http_listener = TcpListener::bind("127.0.0.1:0").await.expect("bind http");
        let http_base = format!("http://{}", http_listener.local_addr().unwrap());
        {
            let uploads = Arc::clone(&uploads);
            let route = Arc::clone(&route);
            let session_requests = Arc::clone(&session_requests);
            let request_paths = Arc::clone(&request_paths);
            let reply = Arc::new(reply);
            let paused_routes = paused_routes.clone();
            tokio::spawn(async move {
                while let Ok((mut stream, _)) = http_listener.accept().await {
                    let uploads = Arc::clone(&uploads);
                    let route = Arc::clone(&route);
                    let session_requests = Arc::clone(&session_requests);
                    let request_paths = Arc::clone(&request_paths);
                    let reply = Arc::clone(&reply);
                    let paused_routes = paused_routes.clone();
                    tokio::spawn(async move {
                        let Some((head, body)) = read_request(&mut stream).await else {
                            return;
                        };
                        let target = request_target(&head);
                        request_paths.lock().unwrap().push(target.clone());
                        let upload = target.starts_with("/api/session/media?");
                        let (status, payload) = if upload {
                            let mut seen = uploads.lock().expect("uploads");
                            seen.push(Upload {
                                path: target.clone(),
                                content_type: header_value(&head, "content-type"),
                                body: body.clone(),
                            });
                            let route = route.lock().expect("route").clone();
                            upload_reply(&route, seen.len() - 1, body.len())
                        } else {
                            let request: serde_json::Value =
                                serde_json::from_slice(&body).unwrap_or_default();
                            session_requests
                                .lock()
                                .unwrap()
                                .push((target.clone(), request.clone()));
                            let Some(response) = reply(&target, &request) else {
                                return;
                            };
                            response
                        };
                        if upload {
                            let wait = route.lock().expect("route").clone();
                            match wait {
                                UploadRoute::OkDelayed { delay_ms } => {
                                    tokio::time::sleep(Duration::from_millis(delay_ms)).await
                                }
                                UploadRoute::OkAfter(release) => release.notified().await,
                                _ => {}
                            }
                        }
                        let pause = paused_routes.lock().unwrap().get(&target).cloned();
                        if let Some(pause) = pause {
                            pause.notified().await;
                        }
                        let response = format!(
                            "HTTP/1.1 {status} {}\r\ncontent-type: application/json\r\n\
                             content-length: {}\r\nconnection: close\r\n\r\n{payload}",
                            if status == 200 { "OK" } else { "Error" },
                            payload.len()
                        );
                        let _ = stream.write_all(response.as_bytes()).await;
                        let _ = stream.flush().await;
                        let _ = stream.shutdown().await;
                    });
                }
            });
        }

        Self {
            ws_url,
            http_base,
            frames,
            events,
            session_requests,
            request_paths,
            paused_routes,
            uploads,
            route,
        }
    }

    /// 上传端点固定成功（默认）或「前 N 次成功后失败」。
    fn fail_uploads_after(&self, after_ok: usize, status: u16, body: &'static str) {
        *self.route.lock().expect("route") = UploadRoute::FailAfter {
            after_ok,
            status,
            body,
        };
    }

    /// 每次上传应答前先压 `delay_ms`（慢链路）。
    fn delay_uploads(&self, delay_ms: u64) {
        *self.route.lock().expect("route") = UploadRoute::OkDelayed { delay_ms };
    }

    fn endpoint(&self) -> GatewayEndpoint {
        GatewayEndpoint {
            ws_url: self.ws_url.clone(),
            http_base: self.http_base.clone(),
            api_key: None,
        }
    }

    fn pause(&self, path: &str) -> Arc<Notify> {
        let latch = Arc::new(Notify::new());
        self.paused_routes
            .lock()
            .unwrap()
            .insert(path.into(), latch.clone());
        latch
    }

    async fn wait_request(&self, path: &str) {
        tokio::time::timeout(Duration::from_secs(2), async {
            while !self
                .request_paths
                .lock()
                .unwrap()
                .iter()
                .any(|request| request == path)
            {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("expected fake HTTP request");
    }

    fn frames(&self) -> Vec<String> {
        self.frames.lock().expect("frames").clone()
    }

    fn uploads(&self) -> Vec<Upload> {
        self.uploads.lock().expect("uploads").clone()
    }
}

fn upload_reply(route: &UploadRoute, seen: usize, size: usize) -> (u16, String) {
    let id = match route {
        UploadRoute::FailAfter {
            after_ok,
            status,
            body,
        } => {
            if seen >= *after_ok {
                return (*status, body.to_string());
            }
            0xAB_C0FFEE_u64 + seen as u64
        }
        _ => 0xAB_C0FFEE_u64 + size as u64,
    };
    (
        200,
        format!(
            r#"{{"ok":true,"media":{{"id":"{id:064x}","mime":"image/jpeg","bytes":{size},"width":8,"height":8}}}}"#
        ),
    )
}

/// 读到请求头 + 按 `Content-Length` 收齐 body。
async fn read_request(stream: &mut tokio::net::TcpStream) -> Option<(String, Vec<u8>)> {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    let head_end = loop {
        let n = stream.read(&mut chunk).await.ok()?;
        if n == 0 {
            return None;
        }
        buf.extend_from_slice(&chunk[..n]);
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos;
        }
    };
    let head = String::from_utf8_lossy(&buf[..head_end]).to_string();
    let body_start = head_end + 4;
    let content_length = header_value(&head, "content-length")
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(0);
    while buf.len() < body_start + content_length {
        let n = stream.read(&mut chunk).await.ok()?;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..n]);
    }
    let body_end = (body_start + content_length).min(buf.len());
    Some((head, buf[body_start..body_end].to_vec()))
}

/// 请求行里的 request-target（含 query）。
fn request_target(head: &str) -> String {
    head.split("\r\n")
        .next()
        .and_then(|line| line.split(' ').nth(1))
        .unwrap_or_default()
        .to_string()
}

fn header_value(head: &str, name: &str) -> Option<String> {
    head.split("\r\n").skip(1).find_map(|line| {
        let (key, value) = line.split_once(':')?;
        key.eq_ignore_ascii_case(name)
            .then(|| value.trim().to_string())
    })
}

/// 建 transport（真实 WS 握手 + HTTP client，指向假网关）。
async fn connect(gateway: &FakeGateway) -> Transport {
    connect_transport(&gateway.endpoint())
        .await
        .expect("connect to the fake gateway")
}

/// 等 HTTP 侧收到 `n` 次上传请求（后台任务推进的观测点）。
async fn wait_for_uploads(gateway: &FakeGateway, n: usize) -> Vec<Upload> {
    for _ in 0..400 {
        let uploads = gateway.uploads();
        if uploads.len() >= n {
            return uploads;
        }
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    panic!("假网关没有在预期时间内收到 {n} 次上传");
}

/// 等 WS 侧收到 `n` 帧。
///
/// 发送是异步的：`send_message` 只是把请求投进写通道，真正的帧要经写任务 + 服务端
/// 各一次调度才落到假网关的记录里——断言前必须有界等待，不能假设"调用返回 = 已送达"。
async fn wait_for_frames(gateway: &FakeGateway, n: usize) -> Vec<String> {
    for _ in 0..400 {
        let frames = gateway.frames();
        if frames.len() >= n {
            return frames;
        }
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    panic!("假网关没有在预期时间内收到 {n} 帧");
}

/// 一条提交的派发（生产的 `dispatch_send_message` 入口）：先挂 pending（与 submit 侧同构），
/// 再交给后台任务链。返回回执接收端——成功路径恒为空，失败路径有且只有一条。
///
/// `chain` 由调用方持有：需要观察「后台任务还没跑完 / 两条提交保序」的用例显式传它；
/// drop 句柄不等于取消任务（tokio 任务在句柄 drop 后照跑）。
fn dispatch(
    app: &mut crate::app::App,
    transport: Option<&Transport>,
    chain: &mut Option<tokio::task::JoinHandle<()>>,
    request_id: &str,
    content: &str,
    images: Vec<CompressedImage>,
) -> mpsc::Receiver<FetchResult> {
    app.chat
        .push_pending(request_id.into(), Submission::new(content, images.clone()));
    let (tx, rx) = mpsc::channel(8);
    super::super::runner::dispatch_send_message(
        app,
        transport,
        chain,
        super::super::runner::OutgoingMessage {
            session_id: "test-session".into(),
            content: content.to_string(),
            tool_call_id: None,
            request_id: request_id.into(),
            images,
        },
        tx,
    );
    rx
}

/// 单条提交的口袋版派发（`req-1`，自己持链尾）。
fn send(
    app: &mut crate::app::App,
    transport: Option<&Transport>,
    content: &str,
    images: Vec<CompressedImage>,
) -> mpsc::Receiver<FetchResult> {
    let mut chain = None;
    dispatch(app, transport, &mut chain, "req-1", content, images)
}

/// 等一条后台写入回执。
async fn wait_for_receipt(rx: &mut mpsc::Receiver<FetchResult>) -> FetchResult {
    tokio::time::timeout(Duration::from_secs(2), rx.recv())
        .await
        .expect("send receipt must arrive")
        .expect("回执通道还开着")
}

async fn apply_written_receipt(app: &mut crate::app::App, rx: &mut mpsc::Receiver<FetchResult>) {
    let result = wait_for_receipt(rx).await;
    assert!(matches!(
        result.payload,
        FetchPayload::SendFinished {
            outcome: SendOutcome::Written,
            ..
        }
    ));
    app.handle_fetch_result(result);
}

#[tokio::test]
async fn images_are_uploaded_in_order_and_ride_the_ws_frame() {
    let gateway = FakeGateway::start().await;
    let transport = connect(&gateway).await;
    let mut app = test_app();

    let images = vec![image(0xAA, 300), image(0xBB, 120)];
    let mut rx = send(&mut app, Some(&transport), "看这两张", images);

    // WS：一条消息帧，带两条引用（顺序 = 提交顺序）。帧到达 = 两次上传已完成
    // （后台任务是「先逐张上传再发帧」，所以从帧反查上传不留竞态窗）。
    let frames = wait_for_frames(&gateway, 1).await;
    assert_eq!(frames.len(), 1);

    // 上传：按提交顺序、原始字节、无 base64（`application/octet-stream`）。
    let uploads = gateway.uploads();
    assert_eq!(uploads.len(), 2, "两张图 = 两次上传");
    assert_eq!(
        uploads[0].path,
        "/api/session/media?session_id=test-session"
    );
    assert_eq!(uploads[0].body, vec![0xAA; 300]);
    assert_eq!(
        uploads[1].path,
        "/api/session/media?session_id=test-session"
    );
    assert_eq!(uploads[1].body, vec![0xBB; 120]);
    for upload in &uploads {
        assert_eq!(
            upload.content_type.as_deref(),
            Some("application/octet-stream")
        );
    }
    let frame: serde_json::Value = serde_json::from_str(&frames[0]).expect("frame is JSON");
    assert_eq!(frame["request_id"], "req-1");
    assert_eq!(frame["session_id"], "test-session");
    assert_eq!(frame["content"], "看这两张");
    let media = frame["media"].as_array().expect("media array");
    assert_eq!(media.len(), 2);
    for (index, entry) in media.iter().enumerate() {
        assert_eq!(entry["mime"], "image/jpeg");
        assert!(entry["id"].as_str().is_some_and(|id| id.len() == 64));
        assert_eq!(
            entry["bytes"].as_u64(),
            Some(uploads[index].body.len() as u64),
            "引用回显的是该次上传的产物"
        );
    }

    // 成功路径不动 pending：条目等后端的 commit 事件入历史（fake 网关不发）。
    assert_eq!(app.chat.pending.len(), 1, "成功发送不丢 pending 条目");
    assert!(app.toast.is_none(), "成功路径不 toast");
    apply_written_receipt(&mut app, &mut rx).await;
}

/// 纯文本路径的兼容红线：帧与引入图片之前**逐字节相同**（没有 `media` 键），也不产生上传。
#[tokio::test]
async fn a_text_only_message_carries_no_media_key() {
    let gateway = FakeGateway::start().await;
    let transport = connect(&gateway).await;
    let mut app = test_app();

    let mut rx = send(&mut app, Some(&transport), "hello", Vec::new());

    let frames = wait_for_frames(&gateway, 1).await;
    assert_eq!(frames.len(), 1);
    assert_eq!(
        frames[0], r#"{"request_id":"req-1","session_id":"test-session","content":"hello"}"#,
        "无 media 时不产生新键（空媒体不上线）"
    );
    assert!(gateway.uploads().is_empty(), "纯文本不上传");
    assert_eq!(app.chat.pending.len(), 1, "成功发送不丢 pending 条目");
    apply_written_receipt(&mut app, &mut rx).await;
}

#[tokio::test]
async fn a_sent_picture_is_reconciled_on_both_websocket_clients() {
    use crate::ui::chat_view::ChatCell;
    use serde_json::{Value, json};

    let gateway = FakeGateway::start().await;
    let mut sending_transport = connect(&gateway).await;
    let mut subscribing_transport = connect(&gateway).await;
    let mut sender = test_app();
    let mut subscriber = test_app();
    let _receipts = send(
        &mut sender,
        Some(&sending_transport),
        "",
        vec![image(0xAB, 10)],
    );
    let requests = wait_for_frames(&gateway, 1).await;
    let sent: Value = serde_json::from_str(&requests[0]).unwrap();
    let meta = json!({
        "created_at": "2026-01-01T00:00:00Z", "request_id": "gateway-event",
        "session_id": "test-session"
    });
    let frames = [
        json!({"type": "user_message_queued", "origin_request_id": sent["request_id"], "content": "", "media": sent["media"]}),
        json!({"type": "user_message_committed", "message_uuid": "user-picture", "origin_request_ids": [sent["request_id"]], "content": "", "media": sent["media"]}),
    ];
    for mut frame in frames {
        frame
            .as_object_mut()
            .unwrap()
            .extend(meta.as_object().unwrap().clone());
        assert_eq!(
            gateway
                .events
                .send(Message::Text(frame.to_string().into()))
                .unwrap(),
            2
        );
        for (app, transport) in [
            (&mut sender, &mut sending_transport),
            (&mut subscriber, &mut subscribing_transport),
        ] {
            let event = tokio::time::timeout(Duration::from_secs(2), transport.ws.recv_event())
                .await
                .expect("broadcast frame")
                .expect("socket still connected");
            assert_eq!(event.event_type(), frame["type"]);
            app.handle_event(event);
            if frame["type"] == "user_message_queued" {
                assert_eq!(app.chat.pending_len(), 1);
                assert!(app.chat.cells.is_empty());
                assert!(
                    matches!(app.chat.pending[0].cell.cell(), ChatCell::PendingUserMessage(body)
                    if body.text.is_empty() && body.media.len() == 1 && body.media[0].id == sent["media"][0]["id"])
                );
            }
        }
    }
    for app in [&sender, &subscriber] {
        assert_eq!(app.chat.pending_len(), 0);
        assert_eq!(app.chat.len(), 1);
        assert!(
            matches!(app.chat.cells[0].cell(), ChatCell::UserMessage(body)
            if body.text.is_empty() && body.media.len() == 1 && body.media[0].id == sent["media"][0]["id"])
        );
    }
}

fn switch_snapshot(target: &str) -> crate::protocol::WingEvent {
    let mut event = sync_event(vec![], None, vec![], vec![], None);
    if let crate::protocol::WingEvent::SyncSession(SessionSnapshot {
        session_id,
        pending_user_messages,
        ..
    }) = &mut event
    {
        *session_id = target.into();
        pending_user_messages.clear();
    }
    event
}

fn assert_waits_for_target_snapshot(app: &mut crate::app::App, target: &str) {
    use crate::app::AppIntent;
    use crossterm::event::KeyCode;

    app.input.set_text("next message");
    app.input.insert_image(image(0x01, 10));
    app.handle_event(switch_snapshot("test-session"));
    assert_eq!(app.session_id(), Some("test-session"));
    assert!(!app.user_input_ready());
    app.handle_key(key(KeyCode::Enter));
    assert_eq!(app.input.text(), "next message[Image #1 8×8 10B]");
    assert!(
        !app.drain_intents()
            .iter()
            .any(|intent| matches!(intent, AppIntent::SendMessage { .. }))
    );

    app.handle_event(switch_snapshot(target));
    assert_eq!(app.session_id(), Some(target));
    assert!(app.user_input_ready());
    app.handle_key(key(KeyCode::Enter));
    assert!(app.input.is_empty());
    assert!(app.drain_intents().iter().any(
        |intent| matches!(intent, AppIntent::SendMessage { content, images, .. }
        if content == "next message" && images == &[image(0x01, 10)])
    ));
}

#[tokio::test]
async fn an_explicit_switch_waits_for_the_target_snapshot_before_taking_input() {
    use crate::app::runner::{Switch, adopt_new_session};

    let gateway = FakeGateway::start_with_replies(HashMap::from([
        ("/api/session/subscribe", (200, "{}")),
        ("/api/session/unsubscribe", (200, "{}")),
    ]))
    .await;
    let transport = connect(&gateway).await;
    let mut app = test_app();
    adopt_new_session(
        &mut app,
        &transport,
        Some("test-session".into()),
        "target".into(),
        Switch::Resume,
    )
    .await;
    assert_eq!(
        gateway
            .session_requests
            .lock()
            .unwrap()
            .iter()
            .map(|(path, _)| path.as_str())
            .collect::<Vec<_>>(),
        &["/api/session/subscribe", "/api/session/unsubscribe"]
    );
    assert_waits_for_target_snapshot(&mut app, "target");
    assert!(gateway.frames().is_empty());
}

#[tokio::test]
async fn an_upload_failure_cannot_restore_the_old_draft_while_the_new_snapshot_is_pending() {
    use crate::app::runner::{Switch, adopt_new_session};

    let gateway = FakeGateway::start_with_replies(HashMap::from([
        ("/api/session/subscribe", (200, "{}")),
        ("/api/session/unsubscribe", (200, "{}")),
    ]))
    .await;
    gateway.fail_uploads_after(
        0,
        400,
        r#"{"error":"bad_media","detail":"rejected old image"}"#,
    );
    let transport = connect(&gateway).await;
    let mut app = test_app();
    let mut rx = send(
        &mut app,
        Some(&transport),
        "old message",
        vec![image(0x01, 10)],
    );

    adopt_new_session(
        &mut app,
        &transport,
        Some("test-session".into()),
        "target".into(),
        Switch::Resume,
    )
    .await;
    assert_eq!(app.subscription_target(), Some("target"));
    assert_eq!(app.session_id(), Some("test-session"));
    assert_eq!(app.chat.pending_len(), 1);
    app.input.set_text("target draft");
    app.handle_fetch_result(wait_for_receipt(&mut rx).await);
    assert_eq!(app.chat.pending_len(), 0);
    assert!(
        app.toast
            .as_ref()
            .unwrap()
            .message
            .contains("rejected old image")
    );

    app.handle_event(switch_snapshot("target"));
    assert_eq!(app.input.text(), "target draft");
    assert!(gateway.frames().is_empty());
}

#[tokio::test]
async fn a_rejected_subscription_keeps_the_current_session_usable() {
    use crate::app::runner::{Switch, adopt_new_session};

    let gateway = FakeGateway::start_with_replies(HashMap::from([(
        "/api/session/subscribe",
        (500, r#"{"detail":"subscribe refused"}"#),
    )]))
    .await;
    let transport = connect(&gateway).await;
    let mut app = test_app();
    adopt_new_session(
        &mut app,
        &transport,
        Some("test-session".into()),
        "target".into(),
        Switch::Resume,
    )
    .await;
    assert_eq!(
        gateway
            .session_requests
            .lock()
            .unwrap()
            .iter()
            .map(|(path, _)| path.as_str())
            .collect::<Vec<_>>(),
        &["/api/session/subscribe"]
    );
    app.handle_event(switch_snapshot("target"));
    assert_eq!(app.session_id(), Some("test-session"));
    assert!(app.user_input_ready());
    assert!(
        app.toast
            .as_ref()
            .unwrap()
            .message
            .contains("subscribe refused")
    );
    let _receipts = send(&mut app, Some(&transport), "still subscribed", vec![]);
    let sent: serde_json::Value =
        serde_json::from_str(&wait_for_frames(&gateway, 1).await[0]).unwrap();
    assert_eq!(sent["session_id"], "test-session");
}

#[tokio::test]
async fn session_recovery_resumes_or_opens_a_read_only_draft() {
    use crate::app::runner::{apply_fetch_result, recover_subscription, refresh_draft};
    use crate::app::transport::Recovery;
    use std::sync::atomic::{AtomicUsize, Ordering};

    for (code, body, expected) in [
        (
            404,
            r#"{"error":"session_not_found","detail":"missing"}"#,
            Recovery::Missing,
        ),
        (
            404,
            r#"{"error":"session_archived","detail":"archived"}"#,
            Recovery::Archived,
        ),
        (
            200,
            r#"{"session_id":"test-session"}"#,
            Recovery::Resumed("test-session".into()),
        ),
    ] {
        let hook_calls = Arc::new(AtomicUsize::new(0));
        let hook = hook_calls.clone();
        let gateway = FakeGateway::start_with_session_handler(move |path, request| match path {
            "/api/session/resume" => Some((code, body.into())),
            "/api/session/create" => {
                hook.fetch_add(1, Ordering::SeqCst);
                successful_draft_reply(path, request)
            }
            _ => successful_draft_reply(path, request),
        })
        .await;
        let mut transport = Some(connect(&gateway).await);
        let mut app = test_app();
        app.input.set_text("keep this input");
        app.input.insert_image(image(0xFF, 12));
        app.set_connected(false);
        let recovery = recover_subscription(&mut app, &mut transport)
            .await
            .unwrap();
        assert_eq!(recovery, expected);
        let (tx, mut rx) = mpsc::channel(8);
        if matches!(expected, Recovery::Resumed(_)) {
            assert_eq!(app.subscription_target(), Some("test-session"));
            assert!(!app.user_input_ready());
            app.handle_event(switch_snapshot("test-session"));
        } else {
            assert!(app.session_id().is_none());
            assert!(app.subscription_target().is_none());
            assert!(
                app.drain_intents()
                    .into_iter()
                    .any(|intent| matches!(intent, crate::app::AppIntent::ResolveDraft))
            );
            refresh_draft(&mut app, transport.as_ref(), &tx);
            let receipt = wait_for_receipt(&mut rx).await;
            apply_fetch_result(&mut app, &mut transport, &mut None, &tx, receipt);
            if expected == Recovery::Archived {
                let mut terminal =
                    ratatui::Terminal::new(ratatui::backend::TestBackend::new(120, 35)).unwrap();
                draw(&mut app, &mut terminal);
                assert!(
                    frame_text(terminal.backend().buffer())
                        .contains("wing archive --restore test-session")
                );
            }
        }
        assert!(app.user_input_ready());
        assert!(app.input.text().contains("keep this input"));
        assert!(app.input.text().contains("Image #1"));
        assert!(gateway.frames().is_empty());
        let expected_path = if matches!(expected, Recovery::Resumed(_)) {
            "/api/session/subscribe"
        } else {
            "/api/agent/resolve"
        };
        assert_eq!(
            gateway.request_paths.lock().unwrap().as_slice(),
            ["/api/session/resume", expected_path]
        );
        assert_eq!(hook_calls.load(Ordering::SeqCst), 0);
        if !matches!(expected, Recovery::Resumed(_)) {
            let mut chain = None;
            let (_, mut receipt) = submit_first_message(&mut app, &mut transport, &mut chain).await;
            apply_written_receipt(&mut app, &mut receipt).await;
            assert_eq!(hook_calls.load(Ordering::SeqCst), 1);
        }
    }
}

/// 上传失败：整条不发（不发送半截）、pending 取回、内容回到草稿、warning toast 带原因。
#[tokio::test]
async fn an_upload_failure_sends_nothing_and_gives_the_draft_back() {
    let gateway = FakeGateway::start().await;
    gateway.fail_uploads_after(0, 400, r#"{"error":"bad_media","detail":"not an image"}"#);
    let transport = connect(&gateway).await;
    let mut app = test_app();

    let mut rx = send(&mut app, Some(&transport), "图呢", vec![image(0x01, 10)]);
    let receipt = wait_for_receipt(&mut rx).await;
    app.handle_fetch_result(receipt);

    assert!(gateway.frames().is_empty(), "半截消息绝不发送");
    assert!(app.chat.pending.is_empty(), "pending 条目取回");
    assert_eq!(
        app.input.text(),
        "图呢[Image #1 8×8 10B]",
        "文本与图片 chip 都回到草稿"
    );
    let toast = app.toast.as_ref().expect("failure toast");
    assert_eq!(toast.kind, ToastKind::Warning);
    assert!(
        toast.message.contains("Image upload failed"),
        "{}",
        toast.message
    );
    assert!(toast.message.contains("not an image"), "{}", toast.message);
    assert!(
        toast.message.contains("draft restored"),
        "{}",
        toast.message
    );
    assert_restore_is_pure(&mut app);
}

#[tokio::test]
async fn a_failed_upload_returns_the_original_after_a_reconnect_snapshot() {
    let gateway = FakeGateway::start().await;
    gateway.fail_uploads_after(0, 400, r#"{"error":"bad_media","detail":"not an image"}"#);
    let transport = connect(&gateway).await;
    let mut app = test_app();
    let snapshot = serde_json::from_value::<crate::protocol::WingEvent>(serde_json::json!({
        "type": "sync_session",
        "session_id": "test-session",
        "status": "idle",
        "created_at": "2026-01-01T00:00:00Z",
        "request_id": "sync",
        "pending_user_messages": []
    }))
    .unwrap();
    app.handle_event(snapshot.clone());

    let mut rx = send(
        &mut app,
        Some(&transport),
        "keep this",
        vec![image(0x01, 10)],
    );
    app.set_connected(false);
    app.set_connected(true);
    app.handle_event(snapshot);
    app.drain_intents();
    assert!(app.chat.pending.is_empty());
    app.input.set_text("new draft");
    app.handle_fetch_result(wait_for_receipt(&mut rx).await);

    assert!(gateway.frames().is_empty());
    assert_eq!(app.input.text(), "new draft\nkeep this[Image #1 8×8 10B]");
    assert_restore_is_pure(&mut app);
}

/// 多张图中的第 2 张失败：第 3 张不再上传，整条不发（顺序语义 + 不留半截），
/// 三张**全部**回到草稿（发出去的半截不成立，用户拿到的是完整原件）。
#[tokio::test]
async fn a_failure_stops_the_remaining_uploads_and_the_send() {
    let gateway = FakeGateway::start().await;
    gateway.fail_uploads_after(1, 400, r#"{"error":"bad_media","detail":"too large"}"#);
    let transport = connect(&gateway).await;
    let mut app = test_app();

    let images = vec![image(0x01, 10), image(0x02, 20), image(0x03, 30)];
    let mut rx = send(&mut app, Some(&transport), "三张", images);
    let receipt = wait_for_receipt(&mut rx).await;
    app.handle_fetch_result(receipt);

    let uploads = gateway.uploads();
    assert_eq!(uploads.len(), 2, "第 3 张不再尝试：失败就停");
    assert!(gateway.frames().is_empty(), "整条不发");
    assert!(app.chat.pending.is_empty());
    assert_eq!(
        app.input.text(),
        "三张[Image #1 8×8 10B][Image #2 8×8 20B][Image #3 8×8 30B]",
        "失败不吞图：整条原件回到草稿"
    );
    assert_restore_is_pure(&mut app);
}

/// 网关断开（transport 为 None）：不上传、不发送，文本与图片回到草稿 + toast 说明。
#[tokio::test]
async fn a_disconnected_gateway_gives_the_message_back() {
    let mut app = test_app();
    // 无连接 = 纯本地回填：派发同步做完，不 spawn、无回执。
    let mut rx = send(&mut app, None, "hello", vec![image(0x01, 10)]);
    assert!(rx.try_recv().is_err(), "无连接不产生回执");

    assert!(app.chat.pending.is_empty());
    assert_eq!(app.input.text(), "hello[Image #1 8×8 10B]", "内容回到草稿");
    let toast = app.toast.as_ref().expect("failure toast");
    assert_eq!(toast.kind, ToastKind::Warning);
    assert_eq!(
        toast.message,
        "Not sent — gateway disconnected; draft restored"
    );
    assert_restore_is_pure(&mut app);
}

/// 无媒体的断连路径（toast 保留旧子句 + 说明内容去向）：纯文本也走同一条回填路径，
/// 文本原样回到草稿。
#[tokio::test]
async fn a_text_only_send_also_gives_the_text_back() {
    let mut app = test_app();
    send(&mut app, None, "hello", Vec::new());
    let toast = app.toast.as_ref().expect("failure toast");
    assert_eq!(
        toast.message,
        "Not sent — gateway disconnected; draft restored"
    );
    assert_eq!(app.input.text(), "hello");
}

#[test]
fn rejected_send_preserves_line_endings_from_a_rewound_draft() {
    use crate::app::AppIntent;
    use crate::protocol::{EventMeta, WingEvent};
    use crossterm::event::KeyCode;

    let mut app = test_app();
    let original = "a\rb\r\nc\nd";
    let mut snapshot = sync_event(vec![], None, vec![], vec![], None);
    let WingEvent::SyncSession(state) = &mut snapshot else {
        unreachable!("sync_event builds a session snapshot");
    };
    state.draft = Some(original.into());
    app.handle_event(snapshot);
    app.handle_key(key(KeyCode::Enter));
    let sent = app
        .drain_intents()
        .into_iter()
        .find_map(|intent| match intent {
            AppIntent::SendMessage {
                content,
                request_id,
                ..
            } => Some((content, request_id)),
            _ => None,
        });
    let (content, request_id) = sent.expect("rewound draft can be submitted");
    assert_eq!(content, original);

    app.handle_paste("新稿");
    app.handle_event(WingEvent::Error {
        message: "Session is busy".into(),
        status_code: 409,
        error_code: None,
        detail: None,
        meta: EventMeta {
            created_at: "2026-01-01T00:00:00Z".into(),
            session_id: Some("test-session".into()),
            request_id,
            cursor: None,
            baseline_cursor: None,
            bootstrap_id: None,
            fallback_reason: None,
        },
    });
    assert!(app.chat.pending.is_empty());
    assert_eq!(app.input.expand_and_get_text(), format!("新稿\n{original}"));
}

#[test]
fn failed_send_restores_original_line_endings_and_whitespace() {
    for raw in ["a\rb\r\nc\nd", "a\rb", "x \r\n"] {
        for draft in ["", "新稿"] {
            let mut app = app_with_draft(draft);
            app.input.move_left();
            send(&mut app, None, raw, vec![]);
            assert!(app.chat.pending.is_empty());

            let expected = if draft.is_empty() {
                raw.to_owned()
            } else {
                format!("{draft}\n{raw}")
            };
            assert_eq!(
                app.input.expand_and_get_text(),
                expected,
                "restoring {raw:?} into {draft:?}"
            );
            assert_eq!(
                app.input.submit_payload().text,
                expected.trim(),
                "resubmitting {raw:?} from {draft:?}"
            );
        }
    }
}

#[test]
fn failed_image_only_send_adds_no_line_to_an_existing_draft() {
    let mut app = app_with_draft("新稿");
    app.input.move_left();
    send(&mut app, None, "", vec![image(0x01, 10)]);

    assert_eq!(app.input.text(), "新稿[Image #1 8×8 10B]");
    assert_eq!(app.input.expand_and_get_text(), "新稿");
}

/// 回填时草稿里已经有东西（用户在消息在飞的那几秒里又打了字）：**不覆盖**——
/// 失败的消息追加在末尾，草稿里原有的内容（含 chip）一根不动。
#[tokio::test]
async fn a_refill_appends_after_a_draft_the_user_retyped_in() {
    let mut app = test_app();
    app.submit_message(crate::ui::input_area::SubmitPayload {
        text: "第一句".into(),
        images: vec![crate::ui::input_area::ImagePayload {
            image: image(0x07, 12),
            label: "[Image #1 8×8 12B]".into(),
        }],
    });
    app.drain_intents();
    // 消息在飞：用户又写了一句（光标在草稿中间，回填必须落到整份草稿末尾）。
    app.input.set_text("第二句");
    app.input.insert_str("\n接着写");
    app.input.cursor_row = 0;
    app.input.cursor_col = 0;

    send(&mut app, None, "第一句", vec![image(0x07, 12)]);

    assert_eq!(
        app.input.text(),
        "第二句\n接着写\n第一句[Image #1 8×8 12B]",
        "用户新写的没有被吃掉，失败的消息接在末尾"
    );
}

/// WS 发不出去（死连接）：同一失败契约（内容回到草稿 + `Send failed` toast），且不发半截。
#[tokio::test]
async fn a_dead_ws_connection_fails_the_send_with_the_same_contract() {
    let gateway = FakeGateway::start().await;
    let release = Arc::new(Notify::new());
    *gateway.route.lock().unwrap() = UploadRoute::OkAfter(Arc::clone(&release));
    let mut transport = connect(&gateway).await;
    let mut app = test_app();

    let mut rx = send(&mut app, Some(&transport), "hi", vec![image(0x05, 4)]);
    wait_for_uploads(&gateway, 1).await;
    gateway.events.send(Message::Close(None)).unwrap();
    assert!(
        tokio::time::timeout(Duration::from_secs(2), transport.ws.recv_event())
            .await
            .unwrap()
            .is_none()
    );
    app.set_connected(false);
    app.set_connected(true);
    app.handle_event(sync_event(vec![], None, vec![], vec![], None));
    assert!(app.chat.pending.is_empty());
    release.notify_one();
    let receipt = wait_for_receipt(&mut rx).await;
    app.handle_fetch_result(receipt);
    assert!(app.chat.pending.is_empty(), "pending 条目取回");
    assert_eq!(app.input.text(), "hi[Image #1 8×8 4B]", "内容回到草稿");
    assert!(gateway.frames().is_empty());
    let toast = app.toast.as_ref().expect("failure toast");
    assert_eq!(toast.kind, ToastKind::Warning);
    assert!(
        toast.message.starts_with("Send failed"),
        "{}",
        toast.message
    );
    assert!(
        toast.message.ends_with("draft restored"),
        "{}",
        toast.message
    );
}

/// 失败回执到达时 pending 条目已经不在队列里（被打断丢弃 / 已提升 / 换过会话）：只提示
/// 原因，**不假装回填**（草稿一根不动，toast 也不说 `draft restored`——那句只属于真的
/// 把内容还回去的路径）。
#[tokio::test]
async fn a_failure_receipt_with_no_pending_entry_only_toasts() {
    let mut app = test_app();
    app.input.set_text("draft");

    app.handle_fetch_result(FetchResult {
        session_id: "test-session".into(),
        payload: FetchPayload::SendFinished {
            request_id: "req-gone".into(),
            outcome: SendOutcome::Unsent("Not sent — gateway disconnected".into()),
        },
    });

    let toast = app.toast.as_ref().expect("failure toast");
    assert_eq!(toast.kind, ToastKind::Warning);
    assert!(toast.message.contains("Not sent"), "{}", toast.message);
    assert!(
        !toast.message.contains("draft restored"),
        "没有回填就不说回填：{}",
        toast.message
    );
    assert_eq!(app.input.text(), "draft", "草稿不被碰");
    assert!(app.chat.pending.is_empty());
}

/// 派发**不等整条往返**：慢链路（每次上传 400 ms）下 `dispatch_send_message` 返回后，
/// 调用方继续跑（这里观察到后台任务已经把上传请求发出去），而整条**还没**完成——链尾
/// 未结束、帧没发出去；随后后台任务自己走完。
///
/// 这是「上传 + 发送已移出事件循环」的机制级断言：派发返回时整条**还在飞**（链尾在跑、
/// 上传请求已发出而应答未回、帧还没有），随后由后台任务自己走完，调用方没有任何等待。
#[tokio::test]
async fn dispatch_returns_before_the_round_trip_finishes() {
    let gateway = FakeGateway::start().await;
    gateway.delay_uploads(400);
    let transport = connect(&gateway).await;
    let mut app = test_app();

    let mut chain = None;
    let mut rx = dispatch(
        &mut app,
        Some(&transport),
        &mut chain,
        "req-1",
        "慢链路",
        vec![image(0x01, 16)],
    );

    // 派发已返回，调用方还能继续做事：后台任务把上传请求发了出去（任务确实在跑），
    // 而 400 ms 的上传应答还没回——帧不可能已经在路上。
    wait_for_uploads(&gateway, 1).await;
    let handle = chain.as_ref().expect("派发必须挂上链尾");
    assert!(
        !handle.is_finished(),
        "派发返回时整条往返不该已经跑完（那正是内联 await 的形态）"
    );
    assert!(
        gateway.frames().is_empty(),
        "上传应答还没回，帧不该已经发出"
    );

    // 后台任务自己走完：帧到达并报告本地写入成功。
    let frames = wait_for_frames(&gateway, 1).await;
    assert_eq!(frames.len(), 1);
    apply_written_receipt(&mut app, &mut rx).await;
}

/// 两条快速提交（第一条的图还在上传、用户又发了一条）保持**提交顺序**。
///
/// 后端按帧到达顺序入队（消息顺序是合并语义的一部分），而内联 await 的形态天然串行；
/// 挪进后台后靠链尾串行（`spawn_send_message`）。第一条 2 张图（2×150 ms），第二条
/// 1 张（150 ms）：不串行时第二条会先到（测试会红），串行时严格按提交序。
#[tokio::test]
async fn two_quick_submissions_keep_their_order() {
    let gateway = FakeGateway::start().await;
    gateway.delay_uploads(150);
    let transport = connect(&gateway).await;
    let mut app = test_app();
    let mut chain = None;

    let mut rx_a = dispatch(
        &mut app,
        Some(&transport),
        &mut chain,
        "req-a",
        "first",
        vec![image(0xAA, 300), image(0xAB, 300)],
    );
    let mut rx_b = dispatch(
        &mut app,
        Some(&transport),
        &mut chain,
        "req-b",
        "second",
        vec![image(0xBB, 40)],
    );

    let frames = wait_for_frames(&gateway, 2).await;
    let contents: Vec<serde_json::Value> = frames
        .iter()
        .map(|f| serde_json::from_str(f).expect("frame is JSON"))
        .collect();
    assert_eq!(contents[0]["content"], "first", "{frames:?}");
    assert_eq!(contents[1]["content"], "second", "{frames:?}");

    // 上传也按提交序：第一条的两张先上，第二条的一张后上。
    let uploads = gateway.uploads();
    assert_eq!(uploads.len(), 3, "三次上传");
    assert_eq!(uploads[0].body, vec![0xAA; 300]);
    assert_eq!(uploads[1].body, vec![0xAB; 300]);
    assert_eq!(uploads[2].body, vec![0xBB; 40]);
    apply_written_receipt(&mut app, &mut rx_a).await;
    apply_written_receipt(&mut app, &mut rx_b).await;
}

/// 回填是**纯数据恢复**：不产生 intent（不重发、不重复上传）、不往 chat 里写 cell。
fn assert_restore_is_pure(app: &mut crate::app::App) {
    assert!(
        app.drain_intents().is_empty(),
        "回填不发任何 intent（重发 / 上传都没有）"
    );
    assert!(app.chat.cells.is_empty(), "回填不写 chat（内容只回草稿）");
}

#[tokio::test]
async fn expired_snapshot_uses_only_the_subscribed_target_and_can_retry() {
    use crate::app::AppIntent;
    use crate::app::runner::{
        OutgoingMessage, Switch, adopt_new_session, dispatch_send_message, request_session_snapshot,
    };
    use crate::ui::chat_view::ChatCell;
    use crossterm::event::KeyCode;

    let gateway = FakeGateway::start_with_replies(HashMap::from([
        ("/api/session/subscribe", (200, "{}")),
        ("/api/session/unsubscribe", (200, "{}")),
    ]))
    .await;
    let transport = connect(&gateway).await;
    let mut app = test_app();
    app.chat
        .push(ChatCell::UserMessage("old transcript".into()));
    adopt_new_session(
        &mut app,
        &transport,
        Some("test-session".into()),
        "target".into(),
        Switch::Resume,
    )
    .await;
    let deadline = app.snapshot_deadline().unwrap();
    app.input.set_text("target draft");
    app.input.insert_image(image(0x01, 10));
    app.expire_session_snapshot(deadline - Duration::from_millis(1));
    app.handle_key(key(KeyCode::Enter));
    assert!(!app.user_input_ready());
    assert_eq!(app.input.text(), "target draft[Image #1 8×8 10B]");
    assert!(app.drain_intents().is_empty());

    app.expire_session_snapshot(deadline);
    assert_eq!(app.session_id(), Some("target"));
    assert!(app.user_input_ready());
    assert!(app.snapshot_deadline().is_none());
    assert!(
        matches!(app.chat.cells.as_slice(), [cell] if matches!(cell.cell(), ChatCell::WarningMessage(text) if text.contains("/sync")))
    );
    app.handle_event(switch_snapshot("test-session"));
    assert_eq!(app.session_id(), Some("target"));
    app.handle_key(key(KeyCode::Enter));
    let Some(AppIntent::SendMessage {
        content,
        tool_call_id,
        request_id,
        images,
    }) = app
        .drain_intents()
        .into_iter()
        .find(|intent| matches!(intent, AppIntent::SendMessage { .. }))
    else {
        panic!("the confirmed target must be able to receive input");
    };
    let (tx, _rx) = mpsc::channel(8);
    dispatch_send_message(
        &mut app,
        Some(&transport),
        &mut None,
        OutgoingMessage {
            session_id: "target".into(),
            content,
            tool_call_id,
            request_id,
            images,
        },
        tx,
    );
    let sent: serde_json::Value =
        serde_json::from_str(&wait_for_frames(&gateway, 1).await[0]).unwrap();
    assert_eq!(sent["session_id"], "target");
    assert_eq!(
        gateway.uploads()[0].path,
        "/api/session/media?session_id=target"
    );

    app.input.set_text("/sync");
    app.handle_key(key(KeyCode::Enter));
    assert!(
        app.drain_intents()
            .iter()
            .any(|intent| matches!(intent, AppIntent::RefreshSession))
    );
    request_session_snapshot(&mut app, Some(&transport)).await;
    assert!(!app.user_input_ready());
    assert_eq!(
        gateway.session_requests.lock().unwrap().last().unwrap().0,
        "/api/session/subscribe"
    );
    app.handle_event(switch_snapshot("target"));
    assert!(app.user_input_ready());
    assert!(!app.history_incomplete);
}

#[tokio::test]
async fn an_unacknowledged_write_survives_disconnect_and_can_be_recovered_explicitly() {
    use crossterm::event::KeyCode;

    let gateway = FakeGateway::start().await;
    let transport = connect(&gateway).await;
    let mut app = test_app();
    let mut rx = send(
        &mut app,
        Some(&transport),
        "original",
        vec![image(0x17, 10)],
    );
    wait_for_frames(&gateway, 1).await;
    apply_written_receipt(&mut app, &mut rx).await;
    app.set_connected(false);
    app.set_connected(true);
    let mut snapshot = switch_snapshot("test-session");
    if let crate::protocol::WingEvent::SyncSession(snapshot) = &mut snapshot {
        snapshot.messages.push(
            serde_json::json!({"role": "user", "uuid": "history-uuid", "content": "original"}),
        );
    }
    app.handle_event(snapshot);
    assert!(app.input.is_empty());
    assert_eq!(app.local_sends.len(), 1);

    app.await_session_snapshot("target".into());
    app.handle_event(switch_snapshot("target"));
    assert!(app.try_frontend_command("/recover"));
    assert!(app.input.is_empty());

    app.await_session_snapshot("test-session".into());
    app.handle_event(switch_snapshot("test-session"));
    app.input.set_text("/recover");
    app.update_popup_from_input();
    app.handle_key(key(KeyCode::Enter));
    assert_eq!(app.input.text(), "original[Image #1 8×8 10B]");
    assert!(app.local_sends.is_empty());
    assert!(
        !app.drain_intents()
            .iter()
            .any(|intent| matches!(intent, crate::app::AppIntent::SendMessage { .. }))
    );
    assert_eq!(gateway.frames().len(), 1);
}

#[tokio::test]
async fn oversized_initial_snapshot_reconnects_live_only_and_sync_requests_replay() {
    use crate::app::runner::{
        Switch, adopt_new_session, recover_subscription, request_session_snapshot,
    };
    use crate::gateway::{CloseReason, GatewayClient, Limits};
    use serde_json::json;

    let gateway = FakeGateway::start_with_replies(HashMap::from([
        ("/api/session/resume", (200, r#"{"session_id":"target"}"#)),
        ("/api/session/subscribe", (200, "{}")),
        ("/api/session/unsubscribe", (200, "{}")),
    ]))
    .await;
    let ws = GatewayClient::connect_with_limits(
        &gateway.ws_url,
        None,
        Limits {
            max_buffered_bytes: 128,
            ..Limits::default()
        },
    )
    .await
    .unwrap();
    let mut first = Transport::new(
        ws,
        wing_api_client::GatewayClient::new(&gateway.http_base, None).unwrap(),
    );
    let mut app = test_app();
    adopt_new_session(
        &mut app,
        &first,
        Some("test-session".into()),
        "target".into(),
        Switch::Resume,
    )
    .await;
    assert!(!app.user_input_ready());

    let chunk = json!({"type": "_chunk", "id": "history", "index": 0, "count": 2,
        "of_type": "sync_session", "data": "x".repeat(129)});
    gateway
        .events
        .send(Message::Text(chunk.to_string().into()))
        .unwrap();
    assert!(
        tokio::time::timeout(Duration::from_secs(2), first.ws.recv_event())
            .await
            .unwrap()
            .is_none()
    );
    assert!(matches!(
        first.ws.close_reason(),
        Some(CloseReason::ReassemblyFailed { .. })
    ));
    app.note_connection_lost(first.ws.close_reason());
    drop(first);
    assert_eq!(app.session_id(), Some("test-session"));
    assert!(!app.user_input_ready());

    let mut second = Some(connect(&gateway).await);
    recover_subscription(&mut app, &mut second).await.unwrap();
    let mut second = second.unwrap();
    assert_eq!(app.session_id(), Some("target"));
    assert!(app.user_input_ready());
    assert!(app.history_incomplete);
    {
        let requests = gateway.session_requests.lock().unwrap();
        let subscriptions = requests
            .iter()
            .filter(|(path, _)| path == "/api/session/subscribe")
            .map(|(_, body)| body.clone())
            .collect::<Vec<_>>();
        assert_eq!(
            subscriptions,
            [
                json!({"session_id": "target"}),
                json!({"session_id": "target", "replay": false})
            ]
        );
    }

    let live = json!({"type": "user_message_queued", "session_id": "target", "origin_request_id": "live",
        "content": "live input", "media": [], "created_at": "2026-01-01T00:00:00Z", "request_id": "event"});
    gateway
        .events
        .send(Message::Text(live.to_string().into()))
        .unwrap();
    let event = tokio::time::timeout(Duration::from_secs(2), second.ws.recv_event())
        .await
        .unwrap()
        .unwrap();
    app.handle_event(event);
    assert_eq!(app.chat.pending[0].request_id, "live");

    request_session_snapshot(&mut app, Some(&second)).await;
    assert_eq!(
        gateway.session_requests.lock().unwrap().last().unwrap().1,
        json!({"session_id": "target"})
    );
    assert!(!app.user_input_ready());
    app.handle_event(switch_snapshot("target"));
    assert!(app.user_input_ready());
    assert!(!app.history_incomplete);
}

/// A real WebSocket codec over a small duplex stream holds a write in flight
/// until the peer reads it, without depending on operating system socket buffers.
async fn connect_with_backpressure(gateway: &FakeGateway) -> (Transport, tokio::io::DuplexStream) {
    use crate::gateway::{GatewayClient, Limits};
    use tokio_tungstenite::{WebSocketStream, tungstenite::protocol::Role};

    let (client, server) = tokio::io::duplex(256);
    let mut peer = WebSocketStream::from_raw_socket(server, Role::Server, None).await;
    peer.send(Message::Text(
        r#"{"type":"connected","client_id":"fake-gw"}"#.into(),
    ))
    .await
    .unwrap();
    let socket = WebSocketStream::from_raw_socket(client, Role::Client, None).await;
    let ws = GatewayClient::from_websocket(socket, Limits::default())
        .await
        .unwrap();
    let transport = Transport::new(
        ws,
        wing_api_client::GatewayClient::new(&gateway.http_base, None).unwrap(),
    );
    (transport, peer.into_inner())
}

#[tokio::test]
async fn writer_failure_reports_uncertain_for_inflight_input_and_unsent_for_queued_input() {
    use crate::gateway::client::MessageWriteError;
    use crate::protocol::ClientRequest;

    let gateway = FakeGateway::start().await;
    let (transport, mut peer) = connect_with_backpressure(&gateway).await;
    let mut app = test_app();
    let mut rx = send(
        &mut app,
        Some(&transport),
        &"x".repeat(16 * 1024),
        vec![image(0x21, 8)],
    );
    tokio::time::timeout(Duration::from_secs(2), peer.read_exact(&mut [0; 2]))
        .await
        .unwrap()
        .unwrap();

    let sender = transport.ws.request_sender();
    let queued = sender.send_confirmed(ClientRequest {
        session_id: "test-session".into(),
        request_id: "queued-behind-write".into(),
        content: "queued".into(),
        tool_call_id: None,
        media: None,
        origin_session_id: None,
    });
    let mut queued = std::pin::pin!(queued);
    assert!(futures_util::poll!(&mut queued).is_pending());
    transport
        .ws
        .send_message(
            "test-session",
            "untracked",
            None,
            "untracked".into(),
            None,
            None,
        )
        .await
        .unwrap();

    drop(peer);
    let receipt = wait_for_receipt(&mut rx).await;
    assert!(matches!(&receipt.payload, FetchPayload::SendFinished {
        request_id, outcome: SendOutcome::Uncertain(_)
    } if request_id == "req-1"));
    app.handle_fetch_result(receipt);
    assert!(app.input.is_empty());
    assert!(app.toast.as_ref().unwrap().message.contains("/recover"));
    assert!(
        matches!(tokio::time::timeout(Duration::from_secs(2), queued).await.unwrap(),
        Err(MessageWriteError::Unsent(reason)) if reason == "Gateway writer stopped before sending")
    );
    assert_eq!(gateway.uploads()[0].body, [0x21; 8]);
}

#[tokio::test]
async fn a_directed_reply_interrupted_during_write_reports_uncertainty() {
    use crate::app::runner::{OutgoingMessage, dispatch_send_message};

    let gateway = FakeGateway::start().await;
    let (transport, mut peer) = connect_with_backpressure(&gateway).await;
    let mut app = test_app();
    let (tx, mut rx) = mpsc::channel(1);
    dispatch_send_message(
        &mut app,
        Some(&transport),
        &mut None,
        OutgoingMessage {
            session_id: "test-session".into(),
            request_id: "reply".into(),
            content: "x".repeat(16 * 1024),
            tool_call_id: Some("ask".into()),
            images: vec![],
        },
        tx,
    );
    tokio::time::timeout(Duration::from_secs(2), peer.read_exact(&mut [0; 2]))
        .await
        .unwrap()
        .unwrap();
    peer.shutdown().await.unwrap();

    let receipt = wait_for_receipt(&mut rx).await;
    assert!(
        matches!(&receipt.payload, FetchPayload::Toast { message, is_error: true }
        if message == "Message delivery unknown: Connection closed during write")
    );
    app.handle_fetch_result(receipt);
    assert!(app.local_sends.is_empty());
    assert_restore_is_pure(&mut app);
}

#[tokio::test]
async fn history_retry_reports_disconnection_and_subscription_failure() {
    use crate::app::runner::request_session_snapshot;

    let gateway = FakeGateway::start_with_replies(HashMap::from([(
        "/api/session/subscribe",
        (503, r#"{"detail":"subscription unavailable"}"#),
    )]))
    .await;
    let transport = connect(&gateway).await;
    let mut app = test_app();
    request_session_snapshot(&mut app, None).await;
    assert_eq!(
        app.toast.as_ref().unwrap().message,
        "History retry needs a connection"
    );
    assert!(gateway.session_requests.lock().unwrap().is_empty());

    request_session_snapshot(&mut app, Some(&transport)).await;
    assert!(
        app.toast
            .as_ref()
            .unwrap()
            .message
            .contains("subscription unavailable")
    );
    assert!(app.user_input_ready());
    assert!(app.snapshot_deadline().is_none());
}

#[tokio::test]
async fn a_late_write_receipt_can_be_recovered_after_a_normal_reconnect() {
    use crate::app::runner::recover_subscription;
    use crate::gateway::CloseReason;

    let gateway = FakeGateway::start_with_replies(HashMap::from([
        (
            "/api/session/resume",
            (200, r#"{"session_id":"test-session"}"#),
        ),
        ("/api/session/subscribe", (200, "{}")),
    ]))
    .await;
    let mut transport = connect(&gateway).await;
    let mut app = test_app();
    let mut rx = send(&mut app, Some(&transport), "late receipt", vec![]);
    wait_for_frames(&gateway, 1).await;
    gateway.events.send(Message::Close(None)).unwrap();
    assert!(
        tokio::time::timeout(Duration::from_secs(2), transport.ws.recv_event())
            .await
            .unwrap()
            .is_none()
    );
    let reason = transport.ws.close_reason();
    assert!(matches!(reason, Some(CloseReason::CloseFrame { .. })));
    app.note_connection_lost(reason);
    apply_written_receipt(&mut app, &mut rx).await;

    let mut replacement = Some(connect(&gateway).await);
    recover_subscription(&mut app, &mut replacement)
        .await
        .unwrap();
    assert!(!app.user_input_ready());
    assert_eq!(
        gateway.session_requests.lock().unwrap().last().unwrap().1,
        serde_json::json!({"session_id": "test-session"})
    );
    app.handle_event(switch_snapshot("test-session"));
    assert!(app.user_input_ready());
    assert!(app.input.is_empty());
    assert!(app.try_frontend_command("/recover"));
    assert_eq!(app.input.text(), "late receipt");
    assert_eq!(gateway.frames().len(), 1);
}

#[tokio::test]
async fn a_rejected_live_only_subscription_keeps_the_send_gate_closed() {
    use crate::app::runner::recover_subscription;
    use crate::gateway::CloseReason;

    let gateway = FakeGateway::start_with_replies(HashMap::from([
        ("/api/session/resume", (200, r#"{"session_id":"target"}"#)),
        (
            "/api/session/subscribe",
            (503, r#"{"detail":"retry later"}"#),
        ),
    ]))
    .await;
    let transport = connect(&gateway).await;
    let mut app = test_app();
    app.await_session_snapshot("target".into());
    app.note_connection_lost(Some(&CloseReason::FrameTooLarge {
        size: 32 * 1024 * 1024,
        max_size: 16 * 1024 * 1024,
    }));
    assert!(
        recover_subscription(&mut app, &mut Some(transport))
            .await
            .is_err()
    );
    assert!(!app.user_input_ready());
    assert!(app.snapshot_deadline().is_none());
    assert!(app.recover_live_only);
    assert_eq!(app.session_id(), Some("test-session"));
    assert_eq!(app.subscription_target(), Some("target"));
    assert_eq!(
        gateway.session_requests.lock().unwrap().last().unwrap().1,
        serde_json::json!({"session_id": "target", "replay": false})
    );
    assert!(gateway.frames().is_empty());
}

#[tokio::test]
async fn a_connected_socket_does_not_bypass_the_snapshot_send_gate() {
    let gateway = FakeGateway::start().await;
    let transport = connect(&gateway).await;
    let mut app = test_app();
    app.await_session_snapshot("test-session".into());

    let mut rx = send(
        &mut app,
        Some(&transport),
        "after sync",
        vec![image(0x11, 8)],
    );
    assert!(rx.try_recv().is_err());
    assert!(gateway.frames().is_empty());
    assert!(gateway.uploads().is_empty());
    assert_eq!(app.input.text(), "after sync[Image #1 8×8 8B]");
    assert!(
        app.toast
            .as_ref()
            .unwrap()
            .message
            .contains("waiting for session sync")
    );
    assert_restore_is_pure(&mut app);
}

const DRAFT_RESOLVE: &str =
    include_str!("../../../../wing-api-client/tests/fixtures/resolved_agent_v2.json");

fn draft_app() -> crate::app::App {
    crate::app::App::with_images(
        None,
        crate::config::AppConfig::default(),
        Some("/launch".into()),
        crate::app::images::Images::disabled(),
    )
}

async fn submit_first_message(
    app: &mut crate::app::App,
    transport: &mut Option<Transport>,
    chain: &mut Option<tokio::task::JoinHandle<()>>,
) -> (String, mpsc::Receiver<FetchResult>) {
    use crate::app::AppIntent;
    use crate::app::runner::{OutgoingMessage, send_from_draft};

    app.handle_key(key(crossterm::event::KeyCode::Enter));
    let (id, content, images) = app
        .drain_intents()
        .into_iter()
        .find_map(|intent| match intent {
            AppIntent::SendMessage {
                request_id,
                content,
                images,
                ..
            } => Some((request_id, content, images)),
            _ => None,
        })
        .expect("submitting the composer queues a send");
    let (tx, mut rx) = mpsc::channel(8);
    send_from_draft(
        app,
        transport.as_ref(),
        OutgoingMessage {
            session_id: String::new(),
            content,
            images,
            tool_call_id: None,
            request_id: id.clone(),
        },
        &tx,
    );
    let receipt = wait_for_receipt(&mut rx).await;
    crate::app::runner::apply_fetch_result(app, transport, chain, &tx, receipt);
    (id, rx)
}

#[tokio::test]
async fn draft_edits_render_the_resolved_config_and_reconnect_without_a_session() {
    use crate::app::transport::Recovery;
    use crate::app::{AppIntent, runner::recover_subscription};
    use ratatui::{Terminal, backend::TestBackend};
    use serde_json::json;

    let gateway = FakeGateway::start_with_session_handler(|target, request| {
        assert_eq!(target, "/api/agent/resolve");
        if request["template"] == "invalid" {
            return Some((
                400,
                r#"{"error":"bad_request","detail":"invalid fixture template"}"#.into(),
            ));
        }
        let mut resolved: serde_json::Value = serde_json::from_str(DRAFT_RESOLVE).unwrap();
        if let Some(template) = request["template"].as_str() {
            resolved["template_name"] = json!(template);
        }
        if let Some(id) = request["agent"]["model_id"].as_str() {
            resolved["model"] = json!("second-model-call");
            resolved["model_id"] = json!(id);
            resolved["model_display_name"] = json!("Resolved Second Model");
            resolved["provider_name"] = json!("second-provider");
        }
        if let Some(thinking) = request["thinking"].as_bool() {
            resolved["thinking"] = json!(thinking);
        }
        if let Some(effort) = request["agent"]["effort"].as_str() {
            resolved["reasoning_effort"] = json!(effort);
        }
        Some((200, resolved.to_string()))
    })
    .await;
    let mut transport = Some(connect(&gateway).await);
    let mut app = crate::app::new_draft_app(
        transport.as_ref().unwrap(),
        crate::config::AppConfig::default(),
        Some("/launch".into()),
    )
    .await
    .unwrap();
    assert_eq!(app.session_id(), None);
    assert_eq!(app.subscription_target(), None);
    assert_eq!(app.status.context_window_tokens, 200_000);

    for command in [
        "/agents draft-alt",
        "/think off",
        "/think high",
        "/agents invalid",
    ] {
        assert!(app.try_frontend_command(command));
        let update = app
            .drain_intents()
            .into_iter()
            .find_map(|intent| match intent {
                AppIntent::UpdateSession(update) => Some(update),
                _ => None,
            })
            .unwrap();
        apply_draft_update(&mut app, &mut transport, update).await;
    }
    assert!(
        app.toast
            .as_ref()
            .unwrap()
            .message
            .contains("invalid fixture template")
    );
    let AppIntent::UpdateSession(update) = AppIntent::set_model("second-id".into()) else {
        unreachable!()
    };
    apply_draft_update(&mut app, &mut transport, update).await;
    app.input.set_text("Keep this during reconnect");
    app.set_connected(false);
    transport = Some(connect(&gateway).await);
    assert_eq!(
        recover_subscription(&mut app, &mut transport)
            .await
            .unwrap(),
        Recovery::Draft
    );
    let (tx, mut rx) = mpsc::channel(8);
    crate::app::runner::refresh_draft(&mut app, transport.as_ref(), &tx);
    let receipt = wait_for_receipt(&mut rx).await;
    crate::app::runner::apply_fetch_result(&mut app, &mut transport, &mut None, &tx, receipt);
    assert_eq!(app.subscription_target(), None);
    assert!(app.user_input_ready());
    assert_eq!(app.input.text(), "Keep this during reconnect");

    let mut terminal = Terminal::new(TestBackend::new(120, 38)).unwrap();
    draw(&mut app, &mut terminal);
    let screen = frame_text(terminal.backend().buffer());
    for label in [
        "Resolved Second Model",
        "second-provider",
        "think:high",
        "draft-alt",
    ] {
        assert!(screen.contains(label), "missing {label:?} in {screen}");
    }
    assert!(app.geometry.status_regions().session_id.is_none());
    let requests = gateway.session_requests.lock().unwrap();
    assert!(
        requests
            .iter()
            .all(|(path, _)| path == "/api/agent/resolve")
    );
    assert_eq!(requests.iter().map(|(_, request)| request).collect::<Vec<_>>(), [
        json!({"workspace":"/launch"}), json!({"workspace":"/launch","template":"draft-alt"}), json!({"workspace":"/launch","template":"draft-alt","thinking":false}),
        json!({"workspace":"/launch","template":"draft-alt","thinking":true,"agent":{"effort":"high"}}), json!({"workspace":"/launch","template":"invalid"}),
        json!({"workspace":"/launch","template":"draft-alt","thinking":true,"agent":{"effort":"high","model_id":"second-id"}}),
        json!({"workspace":"/launch","template":"draft-alt","thinking":true,"agent":{"effort":"high","model_id":"second-id"}}),
    ].iter().collect::<Vec<_>>());
}

async fn apply_draft_update(
    app: &mut crate::app::App,
    transport: &mut Option<Transport>,
    update: crate::app::intent::SessionUpdate,
) {
    let (tx, mut rx) = mpsc::channel(8);
    crate::app::runner::update_draft(app, transport.as_ref(), update, &tx);
    let receipt = wait_for_receipt(&mut rx).await;
    crate::app::runner::apply_fetch_result(app, transport, &mut None, &tx, receipt);
}

fn successful_draft_reply(target: &str, request: &serde_json::Value) -> Option<(u16, String)> {
    use serde_json::json;

    let body = match target {
        "/api/agent/resolve" => DRAFT_RESOLVE.to_owned(),
        "/api/workspace/list?path=%2Fother&limit=1" => json!({"path":"/other"}).to_string(),
        "/api/session/create" => json!({"session_id":request["session_id"], "template_name":"draft-default", "backend":"file"}).to_string(),
        "/api/session/resume" => json!({"session_id":request["session_id"]}).to_string(),
        "/api/session/subscribe" | "/api/session/unsubscribe" => json!({"ok":true}).to_string(),
        "/api/session/send" => json!({"ok":true, "request_id":request["request_id"]}).to_string(),
        _ => panic!("unexpected request {target}"),
    };
    Some((200, body))
}

#[tokio::test]
async fn draft_submits_once_with_replay_then_uploads_and_returns_to_draft() {
    use crate::app::{
        AppIntent,
        runner::{new_draft, resolve_draft},
    };
    use crossterm::event::KeyCode;
    use serde_json::json;

    let gateway = FakeGateway::start_with_session_handler(successful_draft_reply).await;
    let mut transport = Some(connect(&gateway).await);
    let mut app = draft_app();
    resolve_draft(&mut app, transport.as_ref().unwrap())
        .await
        .unwrap();
    for intent in [
        AppIntent::set_thinking(false, Some("high".into())),
        AppIntent::set_workdir("/other".into()),
    ] {
        let AppIntent::UpdateSession(update) = intent else {
            unreachable!()
        };
        apply_draft_update(&mut app, &mut transport, update).await;
    }
    assert!(
        gateway
            .session_requests
            .lock()
            .unwrap()
            .iter()
            .all(|(path, _)| !path.starts_with("/api/session/"))
    );
    app.input.set_text("first message");
    app.input.insert_image(image(0xAB, 32));
    let mut chain = None;
    let (request_id, mut rx) = submit_first_message(&mut app, &mut transport, &mut chain).await;
    let id = app.session_id().unwrap().to_owned();
    assert_eq!(app.subscription_target(), Some(id.as_str()));
    app.input.set_text("second message");
    app.handle_key(key(KeyCode::Enter));
    assert_eq!(app.input.text(), "second message");
    assert!(
        !app.drain_intents()
            .iter()
            .any(|intent| matches!(intent, AppIntent::SendMessage { .. }))
    );
    app.handle_event(switch_snapshot(&id));
    assert!(
        app.chat.pending_submission(&request_id).is_some(),
        "replay preserves the optimistic submission"
    );
    apply_written_receipt(&mut app, &mut rx).await;
    chain.take().unwrap().await.unwrap();
    assert!(gateway.frames().is_empty());
    {
        let requests = gateway.session_requests.lock().unwrap();
        assert_eq!(requests[4].0, "/api/session/create");
        let create = &requests[4].1;
        assert_eq!(create["session_id"], id);
        assert_eq!(create["template_name"], "draft-default");
        assert_eq!(create["workspace"], "/other");
        assert_eq!(create["agent"], json!({"effort":"high"}));
        assert_eq!(create["thinking"], false);
        assert_eq!(
            requests[5],
            (
                "/api/session/subscribe".into(),
                json!({"session_id":id,"replay":true})
            )
        );
        let send = &requests[6].1;
        assert_eq!(requests[6].0, "/api/session/send");
        assert_eq!(send["request_id"], request_id);
        assert_eq!(send["session_id"], id);
        assert_eq!(send["content"], "first message");
        assert_eq!(send["media"][0]["bytes"], 32);
        assert_eq!(gateway.uploads()[0].body, vec![0xAB; 32]);
        assert_eq!(
            gateway.request_paths.lock().unwrap()[4..],
            [
                "/api/session/create".to_string(),
                "/api/session/subscribe".to_string(),
                format!("/api/session/media?session_id={id}"),
                "/api/session/send".to_string(),
            ]
        );
    }

    assert!(app.try_frontend_command("/new"));
    assert!(
        app.drain_intents()
            .iter()
            .any(|intent| matches!(intent, AppIntent::NewDraft))
    );
    let (tx, mut rx) = mpsc::channel(8);
    new_draft(&mut app, transport.as_ref(), &tx);
    let receipt = wait_for_receipt(&mut rx).await;
    crate::app::runner::apply_fetch_result(&mut app, &mut transport, &mut None, &tx, receipt);
    app.handle_event(switch_snapshot(&id));
    assert_eq!(app.session_id(), None);
    assert_eq!(app.subscription_target(), None);
    assert_eq!(app.status.workdir.as_deref(), Some("/launch"));
    assert!(app.status.thinking);
    assert!(app.chat.pending_submission(&request_id).is_none());
    let requests = gateway.session_requests.lock().unwrap();
    assert_eq!(
        requests[7],
        ("/api/session/unsubscribe".into(), json!({"session_id":id}))
    );
    assert_eq!(
        requests[8],
        ("/api/agent/resolve".into(), json!({"workspace":"/launch"}))
    );
    assert_eq!(requests.len(), 9);
}

#[tokio::test]
async fn retry_reuses_the_draft_id_after_a_lost_create_response_and_failed_subscription() {
    use crate::app::runner::resolve_draft;
    use std::sync::atomic::{AtomicBool, Ordering};

    let lose_create = AtomicBool::new(true);
    let reject_subscription = AtomicBool::new(true);
    let gateway = FakeGateway::start_with_session_handler(move |target, request| {
        if target == "/api/session/create" && lose_create.swap(false, Ordering::SeqCst) {
            return None;
        }
        if target == "/api/session/subscribe" && reject_subscription.swap(false, Ordering::SeqCst) {
            return Some((
                500,
                r#"{"error":"internal_error","detail":"subscribe once failed"}"#.into(),
            ));
        }
        successful_draft_reply(target, request)
    })
    .await;
    let mut transport = Some(connect(&gateway).await);
    let mut app = draft_app();
    resolve_draft(&mut app, transport.as_ref().unwrap())
        .await
        .unwrap();
    let mut chain = None;
    app.input.set_text("retry me");
    app.input.insert_image(image(0xCD, 16));
    for _ in 0..2 {
        let (_, mut receipt) = submit_first_message(&mut app, &mut transport, &mut chain).await;
        assert!(receipt.recv().await.is_none());
        assert!(app.session_id().is_none());
        assert!(chain.is_none());
        assert!(gateway.frames().is_empty());
        assert!(gateway.uploads().is_empty());
        assert!(app.input.text().contains("retry me"));
        assert!(app.input.text().contains("Image #1"));
    }
    let (_, mut receipt) = submit_first_message(&mut app, &mut transport, &mut chain).await;
    apply_written_receipt(&mut app, &mut receipt).await;
    chain.take().unwrap().await.unwrap();
    let requests = gateway.session_requests.lock().unwrap();
    assert_eq!(
        requests
            .iter()
            .map(|(path, _)| path.as_str())
            .collect::<Vec<_>>(),
        [
            "/api/agent/resolve",
            "/api/session/create",
            "/api/session/create",
            "/api/session/subscribe",
            "/api/session/subscribe",
            "/api/session/send",
        ]
    );
    let id = app.session_id().unwrap();
    assert_eq!(requests[1].1, requests[2].1);
    for (_, body) in &requests[1..] {
        assert_eq!(body["session_id"], id);
    }
    assert_eq!(requests[5].1["content"], "retry me");
    assert_eq!(gateway.uploads()[0].body, vec![0xCD; 16]);
}

#[tokio::test]
async fn first_upload_failure_retries_http_in_the_created_session_then_uses_live_sends() {
    use crate::app::runner::{OutgoingMessage, dispatch_send_message, resolve_draft};

    let gateway = FakeGateway::start_with_session_handler(successful_draft_reply).await;
    gateway.fail_uploads_after(
        0,
        400,
        r#"{"error":"bad_media","detail":"temporary fixture failure"}"#,
    );
    let mut transport = Some(connect(&gateway).await);
    let mut app = draft_app();
    resolve_draft(&mut app, transport.as_ref().unwrap())
        .await
        .unwrap();
    app.input.set_text("send after uploading");
    app.input.insert_image(image(0xEF, 16));
    let mut chain = None;
    let (_, mut receipt) = submit_first_message(&mut app, &mut transport, &mut chain).await;
    let session_id = app.session_id().unwrap().to_owned();
    app.handle_event(switch_snapshot(&session_id));
    app.handle_fetch_result(wait_for_receipt(&mut receipt).await);
    assert!(app.input.text().contains("send after uploading"));
    assert!(app.input.text().contains("Image #1"));
    assert!(gateway.frames().is_empty());
    assert_eq!(gateway.session_requests.lock().unwrap().len(), 3);

    *gateway.route.lock().unwrap() = UploadRoute::Ok;
    for content in ["send after uploading", "next message"] {
        app.input.set_text(content);
        if content == "send after uploading" {
            app.input.insert_image(image(0xEF, 16));
        }
        app.handle_key(key(crossterm::event::KeyCode::Enter));
        let intent = app
            .drain_intents()
            .into_iter()
            .find_map(|intent| match intent {
                crate::app::AppIntent::SendMessage {
                    request_id,
                    content,
                    images,
                    tool_call_id,
                } => Some(OutgoingMessage {
                    session_id: session_id.clone(),
                    content,
                    images,
                    request_id,
                    tool_call_id,
                }),
                _ => None,
            })
            .unwrap();
        let (tx, mut rx) = mpsc::channel(1);
        dispatch_send_message(&mut app, transport.as_ref(), &mut chain, intent, tx);
        apply_written_receipt(&mut app, &mut rx).await;
    }
    chain.take().unwrap().await.unwrap();
    let frame: serde_json::Value =
        serde_json::from_str(&wait_for_frames(&gateway, 1).await[0]).unwrap();
    assert_eq!(frame["content"], "next message");
    assert_eq!(frame["session_id"], session_id);
    let requests = gateway.session_requests.lock().unwrap();
    assert_eq!(requests.len(), 4);
    assert_eq!(requests[3].0, "/api/session/send");
    assert_eq!(requests[3].1["content"], "send after uploading");
    assert_eq!(requests[3].1["media"][0]["bytes"], 16);
    assert_eq!(gateway.uploads().len(), 2);
}

#[tokio::test]
async fn draft_first_send_waits_for_live_subscription_and_suppresses_reentry() {
    use crate::app::runner::{OutgoingMessage, apply_fetch_result, resolve_draft, send_from_draft};

    let gateway = FakeGateway::start_with_session_handler(successful_draft_reply).await;
    let hold = gateway.pause("/api/session/subscribe");
    let mut transport = Some(connect(&gateway).await);
    let mut app = draft_app();
    resolve_draft(&mut app, transport.as_ref().unwrap())
        .await
        .unwrap();
    let (tx, mut rx) = mpsc::channel(8);
    let mut chain = None;
    for (id, content) in [("first", "first message"), ("next", "next message")] {
        app.chat.push_pending(id.into(), Submission::text(content));
        send_from_draft(
            &mut app,
            transport.as_ref(),
            OutgoingMessage {
                session_id: String::new(),
                content: content.into(),
                request_id: id.into(),
                tool_call_id: None,
                images: vec![],
            },
            &tx,
        );
        gateway.wait_request("/api/session/subscribe").await;
    }
    assert!(app.input.text().contains("next message"));
    assert!(app.draft_opening());
    // The composer can process another key while the subscription response is held.
    app.handle_key(key(crossterm::event::KeyCode::Char('x')));
    assert!(app.input.text().contains('x'));
    gateway.events.send(Message::Close(None)).unwrap();
    assert!(
        tokio::time::timeout(
            Duration::from_secs(2),
            transport.as_mut().unwrap().ws.recv_event()
        )
        .await
        .unwrap()
        .is_none()
    );
    hold.notify_one();
    let receipt = wait_for_receipt(&mut rx).await;
    apply_fetch_result(&mut app, &mut transport, &mut chain, &tx, receipt);
    assert!(chain.is_none());
    assert!(app.session_id().is_none());
    assert!(app.input.text().contains("first message"));
    let requests = gateway.session_requests.lock().unwrap();
    assert_eq!(
        requests
            .iter()
            .map(|(path, _)| path.as_str())
            .collect::<Vec<_>>(),
        [
            "/api/agent/resolve",
            "/api/session/create",
            "/api/session/subscribe"
        ]
    );
}

#[tokio::test]
async fn leaving_a_draft_releases_an_ambiguous_subscription_or_closes_its_socket() {
    use crate::app::runner::{apply_fetch_result, new_draft, resolve_draft, resume_session};
    use std::sync::atomic::{AtomicBool, Ordering};

    for (resume, fail_release) in [(false, false), (false, true), (true, false)] {
        let first_sub = AtomicBool::new(true);
        let remote_id = Arc::new(Mutex::new(None::<String>));
        let subscribed = remote_id.clone();
        let gateway = FakeGateway::start_with_session_handler(move |target, request| {
            if target == "/api/session/subscribe" && first_sub.swap(false, Ordering::SeqCst) {
                *subscribed.lock().unwrap() = Some(request["session_id"].as_str().unwrap().into());
                return None;
            }
            if target == "/api/session/unsubscribe" {
                let mut old = subscribed.lock().unwrap();
                assert_eq!(old.as_deref(), request["session_id"].as_str());
                if fail_release {
                    return Some((
                        503,
                        r#"{"error":"unavailable","detail":"fixture unsubscribe failed"}"#.into(),
                    ));
                }
                *old = None;
            }
            successful_draft_reply(target, request)
        })
        .await;
        let mut transport = Some(connect(&gateway).await);
        let mut app = draft_app();
        resolve_draft(&mut app, transport.as_ref().unwrap())
            .await
            .unwrap();
        app.input.set_text("create once");
        let (_, mut receipt) = submit_first_message(&mut app, &mut transport, &mut None).await;
        assert!(receipt.recv().await.is_none());
        assert!(app.session_id().is_none());
        let socket = transport.as_ref().unwrap().ws.request_sender();
        assert!(remote_id.lock().unwrap().is_some());
        if resume {
            resume_session(&mut app, &mut transport, "existing".into()).await;
            assert_eq!(app.subscription_target(), Some("existing"));
        } else {
            let (tx, mut rx) = mpsc::channel(8);
            new_draft(&mut app, transport.as_ref(), &tx);
            let result = wait_for_receipt(&mut rx).await;
            apply_fetch_result(&mut app, &mut transport, &mut None, &tx, result);
            assert!(app.subscription_target().is_none());
        }
        if fail_release {
            assert!(transport.is_none());
            tokio::time::timeout(Duration::from_secs(2), async {
                while socket.is_open() {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .unwrap();
        } else {
            assert!(remote_id.lock().unwrap().is_none());
            assert!(socket.is_open());
        }
    }
}

#[tokio::test]
async fn draft_uncertain_http_send_holds_later_messages_until_exact_confirmation() {
    use crate::app::runner::{OutgoingMessage, dispatch_send_message, resolve_draft};

    let gateway = FakeGateway::start_with_session_handler(successful_draft_reply).await;
    let release = gateway.pause("/api/session/send");
    let mut transport = Some(connect(&gateway).await);
    let mut app = draft_app();
    resolve_draft(&mut app, transport.as_ref().unwrap())
        .await
        .unwrap();
    app.input.set_text("first by HTTP");
    let mut chain = None;
    let (first, mut first_receipt) =
        submit_first_message(&mut app, &mut transport, &mut chain).await;
    let session_id = app.session_id().unwrap().to_owned();
    app.handle_event(switch_snapshot(&session_id));
    let dispatch_second = |app: &mut crate::app::App, chain: &mut _| {
        let (tx, rx) = mpsc::channel(8);
        app.chat
            .push_pending("second".into(), Submission::text("second by WS"));
        dispatch_send_message(
            app,
            transport.as_ref(),
            chain,
            OutgoingMessage {
                session_id: session_id.clone(),
                content: "second by WS".into(),
                request_id: "second".into(),
                tool_call_id: None,
                images: vec![],
            },
            tx,
        );
        rx
    };
    let mut second = dispatch_second(&mut app, &mut chain);
    let result = tokio::time::timeout(Duration::from_secs(12), first_receipt.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(
        result.payload,
        FetchPayload::SendFinished {
            outcome: SendOutcome::Uncertain(_),
            ..
        }
    ));
    app.handle_fetch_result(result);
    let result = wait_for_receipt(&mut second).await;
    assert!(matches!(
        result.payload,
        FetchPayload::SendFinished {
            outcome: SendOutcome::Unsent(_),
            ..
        }
    ));
    app.handle_fetch_result(result);
    assert!(app.input.text().contains("second by WS"));
    assert!(gateway.frames().is_empty());
    assert_eq!(
        gateway
            .session_requests
            .lock()
            .unwrap()
            .iter()
            .filter(|(path, _)| path == "/api/session/send")
            .count(),
        1
    );

    release.notify_one();
    app.handle_event(serde_json::from_value(serde_json::json!({
        "type":"user_message_accepted", "content":"first by HTTP", "session_id":session_id, "origin_request_id":first, "request_id": first, "created_at":"",
    })).unwrap());
    assert!(
        app.first_send.is_none(),
        "exact stream confirmation releases first-send state"
    );
    let mut second = dispatch_second(&mut app, &mut chain);
    apply_written_receipt(&mut app, &mut second).await;
    assert_eq!(wait_for_frames(&gateway, 1).await.len(), 1);
}

#[tokio::test]
async fn draft_reconnect_keeps_input_and_can_repair_a_removed_template() {
    use crate::app::runner::{
        apply_fetch_result, recover_subscription, refresh_draft, resolve_draft,
    };
    use crate::app::transport::Recovery;
    use std::sync::atomic::{AtomicBool, Ordering};

    let removed = Arc::new(AtomicBool::new(false));
    let remove = removed.clone();
    let gateway = FakeGateway::start_with_session_handler(move |target, request| {
        if target == "/api/agent/resolve"
            && request["template"] == "removed"
            && remove.load(Ordering::SeqCst)
        {
            return Some((
                400,
                r#"{"error":"bad_request","detail":"template was removed"}"#.into(),
            ));
        }
        successful_draft_reply(target, request)
    })
    .await;
    let mut transport = Some(connect(&gateway).await);
    let mut app = draft_app();
    resolve_draft(&mut app, transport.as_ref().unwrap())
        .await
        .unwrap();
    apply_draft_update(
        &mut app,
        &mut transport,
        crate::app::intent::SessionUpdate {
            agent: Some("removed".into()),
            ..Default::default()
        },
    )
    .await;
    app.input.set_text("keep this");
    removed.store(true, Ordering::SeqCst);
    app.set_connected(false);
    transport = Some(connect(&gateway).await);
    assert_eq!(
        recover_subscription(&mut app, &mut transport)
            .await
            .unwrap(),
        Recovery::Draft
    );
    let (tx, mut rx) = mpsc::channel(8);
    refresh_draft(&mut app, transport.as_ref(), &tx);
    let reply = wait_for_receipt(&mut rx).await;
    apply_fetch_result(&mut app, &mut transport, &mut None, &tx, reply);
    assert!(app.user_input_ready());
    assert!(
        app.toast
            .as_ref()
            .unwrap()
            .message
            .contains("template was removed")
    );
    assert!(app.draft_mut().unwrap().resolved.is_none());
    assert_eq!(app.input.text(), "keep this");
    apply_draft_update(
        &mut app,
        &mut transport,
        crate::app::intent::SessionUpdate {
            agent: Some("fixed".into()),
            ..Default::default()
        },
    )
    .await;
    assert!(app.draft_mut().unwrap().resolved.is_some());
    assert!(
        gateway
            .session_requests
            .lock()
            .unwrap()
            .iter()
            .all(|(path, _)| path == "/api/agent/resolve")
    );
}

#[tokio::test]
async fn draft_workdir_validates_on_the_gateway_and_preserves_last_valid_path() {
    use serde_json::json;
    let gateway = FakeGateway::start_with_session_handler(|target, request| {
        let (path, query) = target.split_once('?').unwrap_or((target, ""));
        match path {
            "/api/workspace/roots" => Some((200, json!({"roots":[{"kind":"home","path":"/remote/home"},{"kind":"cwd","path":"/remote/cwd"}]}).to_string())),
            "/api/workspace/list" => {
                let path = url::form_urlencoded::parse(query.as_bytes()).find(|(name, _)| name == "path").unwrap().1;
                match path.as_ref() {
                    "/remote/cwd/project" | "/remote/home/docs" => Some((200, json!({"path":path}).to_string())),
                    "/missing" => Some((404, r#"{"error":"not_found","detail":"directory not found"}"#.into())),
                    "/file" => Some((400, r#"{"error":"bad_request","detail":"not a directory"}"#.into())),
                    _ => panic!("unexpected workspace {path}"),
                }
            }
            "/api/agent/resolve" => {
                let mut response: serde_json::Value = serde_json::from_str(DRAFT_RESOLVE).unwrap();
                let workspace = request["workspace"].as_str().unwrap();
                response["skills"] = json!([workspace]);
                response["rules"] = json!([format!("{workspace}/rules.md"), "/common/rules.md"]);
                Some((200, response.to_string()))
            }
            _ => successful_draft_reply(target, request),
        }
    }).await;
    let mut transport = Some(connect(&gateway).await);
    let mut app = draft_app();
    for (path, effective) in [
        ("project", "/remote/cwd/project"),
        ("~/docs", "/remote/home/docs"),
        ("/missing", "/remote/home/docs"),
        ("/file", "/remote/home/docs"),
    ] {
        apply_draft_update(
            &mut app,
            &mut transport,
            crate::app::intent::SessionUpdate {
                workspace: Some(path.into()),
                ..Default::default()
            },
        )
        .await;
        assert_eq!(app.status.workdir.as_deref(), Some(effective));
        assert_eq!(
            app.draft_mut().unwrap().request.workspace.as_deref(),
            Some(effective)
        );
    }
    assert!(
        app.toast
            .as_ref()
            .unwrap()
            .message
            .contains("not a directory")
    );
    let draft = app.draft_mut().unwrap();
    let resolved = draft.resolved.as_ref().unwrap();
    assert_eq!(resolved.skills, ["/remote/home/docs"]);
    assert_eq!(
        resolved.rules,
        ["/remote/home/docs/rules.md", "/common/rules.md"]
    );
    let facts = app.session_facts.as_ref().unwrap();
    assert_eq!((facts.skills, facts.rules), (1, 2));
    let requests = gateway.session_requests.lock().unwrap();
    assert_eq!(
        requests
            .iter()
            .filter(|(path, _)| path == "/api/agent/resolve")
            .map(|(_, body)| body.clone())
            .collect::<Vec<_>>(),
        [
            json!({"workspace":"/remote/cwd/project"}),
            json!({"workspace":"/remote/home/docs"})
        ]
    );
    assert!(gateway.frames().is_empty());
}

#[tokio::test]
async fn gateway_directory_reply_survives_draft_activation() {
    use crate::app::intent::GatewayDirectory;
    use crate::app::runner::{apply_fetch_result, resolve_draft};
    use wing_api_client::models::CommandsResponse;

    let gateway = FakeGateway::start_with_session_handler(successful_draft_reply).await;
    let mut transport = Some(connect(&gateway).await);
    let client_id = transport.as_ref().unwrap().client_id.clone();
    let mut app = draft_app();
    resolve_draft(&mut app, transport.as_ref().unwrap())
        .await
        .unwrap();
    app.input.set_text("first");
    let mut chain = None;
    let (_, mut receipt) = submit_first_message(&mut app, &mut transport, &mut chain).await;
    apply_written_receipt(&mut app, &mut receipt).await;
    let (tx, _) = mpsc::channel(8);
    let response: CommandsResponse = serde_json::from_value(
        serde_json::json!({"commands":[{"name":"reviewlatecmd","description":"Fixture"}]}),
    )
    .unwrap();
    for (id, expected) in [("stale-client".to_owned(), false), (client_id, true)] {
        apply_fetch_result(
            &mut app,
            &mut transport,
            &mut chain,
            &tx,
            FetchResult {
                session_id: String::new(),
                payload: FetchPayload::Directory {
                    client_id: id,
                    directory: GatewayDirectory::Commands(response.clone()),
                },
            },
        );
        assert_eq!(!app.popup.cache.commands.is_empty(), expected);
    }
}

#[tokio::test]
async fn new_draft_clears_all_routes_after_a_session_switch() {
    use crate::app::runner::{apply_fetch_result, new_draft, resolve_draft, resume_session};
    use std::collections::BTreeSet;

    for lose_b_receipt in [false, true] {
        let attached = Arc::new(Mutex::new(BTreeSet::new()));
        let server_routes = attached.clone();
        let gateway = FakeGateway::start_with_session_handler(move |path, request| {
            let id = request["session_id"].as_str();
            match (path, id) {
                ("/api/session/subscribe", Some(id)) => {
                    server_routes.lock().unwrap().insert(id.to_owned());
                    if lose_b_receipt && id == "B" {
                        return None;
                    }
                }
                ("/api/session/unsubscribe", Some("A")) if !lose_b_receipt => {
                    return Some((
                        503,
                        r#"{"error":"unavailable","detail":"A still attached"}"#.into(),
                    ));
                }
                ("/api/session/unsubscribe", Some(id)) => {
                    assert!(server_routes.lock().unwrap().remove(id));
                }
                _ => {}
            }
            successful_draft_reply(path, request)
        })
        .await;
        let mut transport = Some(connect(&gateway).await);
        let mut app = draft_app();
        resolve_draft(&mut app, transport.as_ref().unwrap())
            .await
            .unwrap();
        resume_session(&mut app, &mut transport, "A".into()).await;
        app.handle_event(switch_snapshot("A"));
        assert_eq!(app.session_id(), Some("A"));
        resume_session(&mut app, &mut transport, "B".into()).await;
        app.handle_event(switch_snapshot("B"));
        assert_eq!(
            app.session_id(),
            Some(if lose_b_receipt { "A" } else { "B" })
        );
        assert_eq!(
            *attached.lock().unwrap(),
            BTreeSet::from(["A".to_owned(), "B".to_owned()])
        );

        let old_socket = transport.as_ref().unwrap().ws.request_sender();
        let (tx, mut rx) = mpsc::channel(8);
        new_draft(&mut app, transport.as_ref(), &tx);
        let reply = wait_for_receipt(&mut rx).await;
        apply_fetch_result(&mut app, &mut transport, &mut None, &tx, reply);
        assert!(app.session_id().is_none());
        let (released, resolves) = {
            let requests = gateway.session_requests.lock().unwrap();
            let released: Vec<_> = requests
                .iter()
                .filter(|(path, _)| path == "/api/session/unsubscribe")
                .map(|(_, req)| req["session_id"].as_str().unwrap().to_owned())
                .collect();
            let resolves = requests
                .iter()
                .filter(|(path, _)| path == "/api/agent/resolve")
                .count();
            (released, resolves)
        };
        assert_eq!(
            released.iter().filter(|id| *id == "A").count(),
            if lose_b_receipt { 1 } else { 2 }
        );
        assert_eq!(released.iter().filter(|id| *id == "B").count(), 1);
        if lose_b_receipt {
            assert_eq!(resolves, 2);
            assert!(attached.lock().unwrap().is_empty());
            assert!(old_socket.is_open());
        } else {
            assert_eq!(
                resolves, 1,
                "failed cleanup needs a replacement socket before resolve"
            );
            assert!(transport.is_none());
            tokio::time::timeout(Duration::from_secs(2), async {
                while old_socket.is_open() {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .unwrap();
            transport = Some(connect(&gateway).await);
            assert_eq!(
                crate::app::runner::recover_subscription(&mut app, &mut transport)
                    .await
                    .unwrap(),
                crate::app::transport::Recovery::Draft
            );
            crate::app::runner::refresh_draft(&mut app, transport.as_ref(), &tx);
            let reply = wait_for_receipt(&mut rx).await;
            apply_fetch_result(&mut app, &mut transport, &mut None, &tx, reply);
            assert!(app.draft_mut().unwrap().resolved.is_some());
        }
    }
}

#[tokio::test]
async fn rejected_retry_checks_the_original_id_before_unlocking_or_adopting() {
    use crate::app::{intent::SessionUpdate, runner::resolve_draft};
    use std::sync::atomic::{AtomicUsize, Ordering};

    // The client-generated id follows the authoritative session-id shape
    // `{YYYYMMDD-HHMMSS}-{8 hex}` (see `protocol::generate_session_id`).
    let id_shape = regex::Regex::new(r"^[0-9]{8}-[0-9]{6}-[0-9a-f]{8}$").unwrap();
    for committed in [false, true] {
        let first_id = Arc::new(Mutex::new(None::<String>));
        let original = first_id.clone();
        let attempts = AtomicUsize::new(0);
        let hook_count = Arc::new(AtomicUsize::new(0));
        let hook = hook_count.clone();
        let gateway = FakeGateway::start_with_session_handler(move |path, request| {
            if path == "/api/session/create" {
                let id = request["session_id"].as_str().unwrap();
                match attempts.fetch_add(1, Ordering::SeqCst) {
                    0 => {
                        *original.lock().unwrap() = Some(id.into());
                        if committed {
                            hook.fetch_add(1, Ordering::SeqCst);
                        }
                        return None;
                    }
                    1 => {
                        assert_eq!(original.lock().unwrap().as_deref(), Some(id));
                        return Some((
                            400,
                            r#"{"error":"bad_request","detail":"template removed"}"#.into(),
                        ));
                    }
                    _ => {
                        assert_ne!(original.lock().unwrap().as_deref(), Some(id));
                        hook.fetch_add(1, Ordering::SeqCst);
                    }
                }
            }
            if path == "/api/session/resume" {
                assert_eq!(
                    request["session_id"].as_str(),
                    original.lock().unwrap().as_deref()
                );
                if !committed {
                    return Some((
                        404,
                        r#"{"error":"session_not_found","detail":"no such session"}"#.into(),
                    ));
                }
            }
            successful_draft_reply(path, request)
        })
        .await;
        let mut transport = Some(connect(&gateway).await);
        let mut app = draft_app();
        resolve_draft(&mut app, transport.as_ref().unwrap())
            .await
            .unwrap();
        app.input.set_text("keep the first submission");
        app.input.insert_image(image(0xA1, 9));
        let mut chain = None;
        let (_, mut receipt) = submit_first_message(&mut app, &mut transport, &mut chain).await;
        assert!(receipt.recv().await.is_none());
        assert!(app.draft_mut().unwrap().creation.is_some());
        let original = first_id.lock().unwrap().clone().unwrap();
        assert!(
            id_shape.is_match(&original),
            "unexpected session id shape: {original}"
        );
        let (_, mut receipt) = submit_first_message(&mut app, &mut transport, &mut chain).await;
        if committed {
            apply_written_receipt(&mut app, &mut receipt).await;
            assert_eq!(app.session_id(), Some(original.as_str()));
        } else {
            assert!(receipt.recv().await.is_none());
            assert!(app.draft_mut().unwrap().creation.is_none());
            assert!(app.input.text().contains("keep the first submission"));
            assert!(app.input.text().contains("Image #1"));
            assert_eq!(hook_count.load(Ordering::SeqCst), 0);
            apply_draft_update(
                &mut app,
                &mut transport,
                SessionUpdate {
                    thinking: Some(false),
                    ..Default::default()
                },
            )
            .await;
            assert_eq!(app.draft_mut().unwrap().request.thinking, Some(false));
            let (_, mut receipt) = submit_first_message(&mut app, &mut transport, &mut chain).await;
            apply_written_receipt(&mut app, &mut receipt).await;
            assert_ne!(app.session_id(), Some(original.as_str()));
        }
        assert_eq!(hook_count.load(Ordering::SeqCst), 1);
        assert_eq!(gateway.uploads()[0].body, vec![0xA1; 9]);
        let requests = gateway.session_requests.lock().unwrap();
        assert_eq!(requests[1].1, requests[2].1);
        assert_eq!(
            requests[3],
            (
                "/api/session/resume".into(),
                serde_json::json!({"session_id":original})
            )
        );
        let sent = requests
            .iter()
            .find(|(path, _)| path == "/api/session/send")
            .unwrap();
        assert_eq!(sent.1["content"], "keep the first submission");
        assert_eq!(sent.1["media"][0]["bytes"], 9);
    }
}

#[tokio::test]
async fn switching_draft_template_clears_prior_overrides_and_keeps_workspace() {
    use crate::app::{intent::SessionUpdate, runner::resolve_draft};
    use serde_json::json;

    let gateway = FakeGateway::start_with_session_handler(|path, request| {
        if path == "/api/agent/resolve" {
            let mut reply: serde_json::Value = serde_json::from_str(DRAFT_RESOLVE).unwrap();
            if let Some(template) = request["template"].as_str() {
                reply["template_name"] = json!(template);
            }
            return Some((200, reply.to_string()));
        }
        successful_draft_reply(path, request)
    })
    .await;
    let mut transport = Some(connect(&gateway).await);
    let mut app = draft_app();
    resolve_draft(&mut app, transport.as_ref().unwrap())
        .await
        .unwrap();
    apply_draft_update(
        &mut app,
        &mut transport,
        SessionUpdate {
            model_id: Some("override-model".into()),
            reasoning_effort: Some("high".into()),
            yolo: Some(true),
            thinking: Some(false),
            ..Default::default()
        },
    )
    .await;
    apply_draft_update(
        &mut app,
        &mut transport,
        SessionUpdate {
            agent: Some("replacement".into()),
            ..Default::default()
        },
    )
    .await;
    assert!(app.status.thinking);
    app.input.set_text("first on replacement");
    let (_, mut receipt) = submit_first_message(&mut app, &mut transport, &mut None).await;
    apply_written_receipt(&mut app, &mut receipt).await;
    let requests = gateway.session_requests.lock().unwrap();
    assert_eq!(
        requests[1].1,
        json!({"workspace":"/launch","agent":{"model_id":"override-model","effort":"high","yolo":true},"thinking":false})
    );
    assert_eq!(
        requests[2].1,
        json!({"workspace":"/launch","template":"replacement"})
    );
    assert_eq!(requests[3].0, "/api/session/create");
    assert_eq!(requests[3].1["workspace"], "/launch");
    assert_eq!(requests[3].1["template_name"], "replacement");
    assert!(requests[3].1.get("agent").is_none());
    assert!(requests[3].1.get("thinking").is_none());
}
