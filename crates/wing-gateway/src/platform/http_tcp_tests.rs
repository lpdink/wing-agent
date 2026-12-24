use std::io::Read as _;

use axum::{
    body::Bytes,
    routing::{any, get, post},
};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::TcpSocket,
    sync::mpsc,
    time::timeout,
};

use super::*;

const WAIT: Duration = Duration::from_secs(10);

async fn open(address: SocketAddr, request: &[u8]) -> TcpStream {
    let mut socket = TcpStream::connect(address).await.unwrap();
    socket.write_all(request).await.unwrap();
    socket
}

async fn send(address: SocketAddr, method: &str, route: &str, body: &str) -> TcpStream {
    let request = format!(
        "{method} {route} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    );
    open(address, request.as_bytes()).await
}

async fn receive(mut socket: TcpStream) -> Vec<u8> {
    let mut response = Vec::new();
    timeout(WAIT, socket.read_to_end(&mut response))
        .await
        .unwrap()
        .unwrap();
    response
}

async fn expect_ok(socket: TcpStream, body: &[u8]) {
    let response = receive(socket).await;
    assert!(response.starts_with(b"HTTP/1.1 200"));
    assert!(response.ends_with(body));
}

#[tokio::test]
async fn independent_requests_enter_business_above_the_former_tcp_and_data_caps() {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let address = listener.local_addr().unwrap();
    let stop = CancellationToken::new();
    let release = CancellationToken::new();
    let (entered, mut arrivals) = mpsc::unbounded_channel();
    let gate = |route| {
        let (entered, release) = (entered.clone(), release.clone());
        move |body: Bytes| {
            let (entered, release) = (entered.clone(), release.clone());
            async move {
                entered.send(route).unwrap();
                release.cancelled().await;
                body
            }
        }
    };
    let work_release = release.clone();
    let routes = Router::new()
        .route(
            "/work",
            post(move |body: Bytes| {
                let release = work_release.clone();
                async move {
                    let size = (body.len() + 1).to_string();
                    let stream = async_stream::stream! {
                        yield Ok::<_, io::Error>(Bytes::from_static(b"!"));
                        release.cancelled().await;
                        yield Ok(body);
                    };
                    ([(header::CONTENT_LENGTH, size)], Body::from_stream(stream))
                }
            }),
        )
        .route("/api/session/send", post(gate("send")))
        .route("/api/session/interrupt", post(gate("control")))
        .route("/gzip", get(|| async { "g".repeat(192 * 1024) }));
    let policy = super::super::RequestPolicy::new(
        "127.0.0.1".into(),
        vec![],
        Arc::new(|| Ok(super::super::AccessMode::Operational(Arc::default()))),
    );
    let router = super::super::app_router(policy, stop.clone(), vec![routes]);
    let server = tokio::spawn(serve(listener, router, stop.clone()));
    let control = send(address, "POST", "/api/session/interrupt", "blocked control").await;
    assert_eq!(
        timeout(WAIT, arrivals.recv()).await.unwrap(),
        Some("control")
    );
    let mut ordinary = Vec::new();
    for _ in 0..529 {
        let mut socket = BufReader::new(send(address, "POST", "/work", "hold").await);
        timeout(WAIT, async {
            let mut headers = String::new();
            while !headers.ends_with("\r\n\r\n") {
                assert_ne!(socket.read_line(&mut headers).await.unwrap(), 0);
            }
            assert!(headers.starts_with("HTTP/1.1 200"));
            assert_eq!(socket.read_u8().await.unwrap(), b'!');
        })
        .await
        .unwrap();
        ordinary.push(socket);
    }
    let feedback = format!(
        "{{\"tool_call_id\":\"ask\",\"content\":\"{}\"}}",
        "x".repeat(70 * 1024)
    );
    let mut feedbacks = Vec::new();
    for _ in 0..9 {
        feedbacks.push(send(address, "POST", "/api/session/send", &feedback).await);
        assert_eq!(timeout(WAIT, arrivals.recv()).await.unwrap(), Some("send"));
    }
    let normal = send(address, "POST", "/api/session/send", "ordinary send").await;
    assert_eq!(timeout(WAIT, arrivals.recv()).await.unwrap(), Some("send"));
    let health = receive(send(address, "GET", "/api/health", "").await).await;
    assert!(health.starts_with(b"HTTP/1.1 200"));
    let packed = b"GET /gzip HTTP/1.1\r\nHost: localhost\r\nAccept-Encoding: gzip\r\nConnection: close\r\n\r\n";
    let response = receive(open(address, packed).await).await;
    let split = response
        .windows(4)
        .position(|chunk| chunk == b"\r\n\r\n")
        .unwrap();
    let headers = std::str::from_utf8(&response[..split]).unwrap();
    assert!(headers.starts_with("HTTP/1.1 200") && headers.contains("content-encoding: gzip"));
    let mut decoded = Vec::new();
    flate2::read::GzDecoder::new(&response[split + 4..])
        .read_to_end(&mut decoded)
        .unwrap();
    assert_eq!(decoded, vec![b'g'; 192 * 1024]);
    assert!(!release.is_cancelled());
    release.cancel();
    expect_ok(control, b"blocked control").await;
    for mut socket in ordinary {
        let mut remaining = Vec::new();
        timeout(WAIT, socket.read_to_end(&mut remaining))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(remaining, b"hold");
    }
    for socket in feedbacks {
        expect_ok(socket, feedback.as_bytes()).await;
    }
    expect_ok(normal, b"ordinary send").await;
    println!(
        "529 started response bodies stayed open; 11 gated handlers entered; health and gzip completed before release"
    );
    stop.cancel();
    server.await.unwrap().unwrap();
}

#[tokio::test]
async fn slow_readers_progress_independently_and_disconnect_drops_the_stream() {
    struct Transfer {
        id: usize,
        ended: mpsc::UnboundedSender<usize>,
    }
    impl Drop for Transfer {
        fn drop(&mut self) {
            let _ = self.ended.send(self.id);
        }
    }
    const CHUNK: &[u8] = &[b'x'; 16 * 1024];
    const CHUNKS: usize = 1024;
    let (entered, mut starting) = mpsc::unbounded_channel();
    let (ended, mut ending) = mpsc::unbounded_channel();
    let routes = Router::new()
        .route(
            "/stream/{id}",
            get(move |axum::extract::Path(id): axum::extract::Path<usize>| {
                let (entered, ended) = (entered.clone(), ended.clone());
                async move {
                    let body = Body::from_stream(async_stream::stream! {
                        let _transfer = Transfer { id, ended };
                        entered.send(id).unwrap();
                        for _ in 0..CHUNKS {
                            yield Ok::<_, io::Error>(Bytes::from_static(CHUNK));
                        }
                    });
                    (
                        [(header::CONTENT_LENGTH, (CHUNKS * CHUNK.len()).to_string())],
                        body,
                    )
                }
            }),
        )
        .route("/", get(|| async { "independent" }));
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let address = listener.local_addr().unwrap();
    let stop = CancellationToken::new();
    let server = tokio::spawn(serve(listener, routes, stop.clone()));
    let mut slow = Vec::new();
    for id in 0..2 {
        let socket = TcpSocket::new_v4().unwrap();
        socket.set_recv_buffer_size(8192).unwrap();
        let mut socket = socket.connect(address).await.unwrap();
        socket
            .write_all(
                format!(
                    "GET /stream/{id} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n"
                )
                .as_bytes(),
            )
            .await
            .unwrap();
        assert_eq!(timeout(WAIT, starting.recv()).await.unwrap(), Some(id));
        slow.push(socket);
    }
    expect_ok(send(address, "GET", "/", "").await, b"independent").await;
    assert!(
        ending.try_recv().is_err(),
        "both transfers must still be held by their peers"
    );
    drop(slow.pop().unwrap());
    assert_eq!(timeout(WAIT, ending.recv()).await.unwrap(), Some(1));
    assert!(ending.try_recv().is_err());
    let complete = receive(slow.pop().unwrap()).await;
    let split = complete
        .windows(4)
        .position(|chunk| chunk == b"\r\n\r\n")
        .unwrap()
        + 4;
    assert_eq!(complete.len() - split, CHUNKS * CHUNK.len());
    assert!(complete[split..].iter().all(|&byte| byte == b'x'));
    assert_eq!(timeout(WAIT, ending.recv()).await.unwrap(), Some(0));
    stop.cancel();
    server.await.unwrap().unwrap();
}

#[tokio::test]
async fn idle_keep_alive_expires_only_between_exchanges() {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let address = listener.local_addr().unwrap();
    let stop = CancellationToken::new();
    let server = tokio::spawn(serve(
        listener,
        Router::new().route("/", get(|| async { "ready" })),
        stop.clone(),
    ));
    let mut partial = open(address, b"GET / HTTP/1.1\r\nHost:").await;
    let started = tokio::time::Instant::now();
    let mut idle = open(address, b"GET / HTTP/1.1\r\nHost: localhost\r\n\r\n").await;
    let mut response = Vec::new();
    timeout(WAIT, idle.read_to_end(&mut response))
        .await
        .unwrap()
        .unwrap();
    assert!(response.starts_with(b"HTTP/1.1 200") && response.ends_with(b"ready"));
    assert!(started.elapsed() >= KEEP_ALIVE_IDLE);
    partial
        .write_all(
            b" localhost\r\n\r\nGET / HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
        )
        .await
        .unwrap();
    let pipelined = receive(partial).await;
    assert_eq!(
        String::from_utf8(pipelined)
            .unwrap()
            .matches("HTTP/1.1 200")
            .count(),
        2
    );
    stop.cancel();
    server.await.unwrap().unwrap();
}

#[tokio::test]
async fn default_body_extractor_accepts_large_data_but_route_limits_and_parse_errors_hold() {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let address = listener.local_addr().unwrap();
    let stop = CancellationToken::new();
    let routes = Router::new()
        .route(
            "/",
            post(|body: Bytes| async move { body.len().to_string() }),
        )
        .route(
            "/limited",
            post(|body: Bytes| async move { body.len().to_string() })
                .layer(DefaultBodyLimit::max(16)),
        )
        .route("/valid", any(|| async { StatusCode::NO_CONTENT }));
    let server = tokio::spawn(serve(listener, routes, stop.clone()));
    let large = "x".repeat(2 * 1024 * 1024 + 1);
    expect_ok(send(address, "POST", "/", &large).await, b"2097153").await;
    let rejected = receive(send(address, "POST", "/limited", &large[..17]).await).await;
    assert!(rejected.starts_with(b"HTTP/1.1 413"));
    let malformed = open(address, b"GET /valid HTTP/1.1\r\nnot a header\r\n\r\n").await;
    assert!(receive(malformed).await.starts_with(b"HTTP/1.1 400"));
    stop.cancel();
    server.await.unwrap().unwrap();
}

#[tokio::test]
async fn split_chunked_upload_preserves_headers_trailers_and_pipeline_auth() {
    use http_body_util::BodyExt;
    use tokio::sync::oneshot;

    let (first_chunk, uploaded) = oneshot::channel();
    let first_chunk = Arc::new(std::sync::Mutex::new(Some(first_chunk)));
    let routes = Router::new().route(
        "/probe",
        post(move |request: Request| async move {
            assert_eq!(request.uri().query(), Some("id=one"));
            let headers = request.headers().get_all("x-probe");
            assert_eq!(
                headers
                    .iter()
                    .map(|value| value.to_str().unwrap())
                    .collect::<Vec<_>>(),
                ["first", "second"]
            );
            let mut body = request.into_body();
            let mut data = Vec::new();
            let mut acknowledged = first_chunk.lock().unwrap().take();
            let mut trailer = None;
            while let Some(frame) = body.frame().await {
                let frame = frame.unwrap();
                if let Some(chunk) = frame.data_ref() {
                    data.extend_from_slice(chunk);
                    if data == b"first"
                        && let Some(entered) = acknowledged.take()
                    {
                        entered.send(()).unwrap();
                    }
                }
                if let Ok(trailers) = frame.into_trailers() {
                    trailer = Some(trailers["x-proof"].to_str().unwrap().to_owned());
                }
            }
            assert_eq!(data, b"first-last");
            assert_eq!(trailer.as_deref(), Some("retained"));
            "upload finalized"
        })
        .get(|| async { StatusCode::IM_A_TEAPOT }),
    );
    let settings =
        serde_json::json!({"gateway": {"auth": {"enabled": true, "keys": [{"key": "fixture"}]}}});
    let auth =
        Arc::new(super::super::AuthPolicy::from_effective(settings.as_object().unwrap()).unwrap());
    let policy = super::super::RequestPolicy::new(
        "127.0.0.1".into(),
        vec![],
        Arc::new(move || Ok(super::super::AccessMode::Operational(auth.clone()))),
    );
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let address = listener.local_addr().unwrap();
    let stop = CancellationToken::new();
    let router = super::super::app_router(policy, stop.clone(), vec![routes]);
    let server = tokio::spawn(serve(listener, router, stop.clone()));
    let mut socket = open(
        address,
        b"POST /probe?id=one HTTP/1.1\r\nHost: localhost\r\nAuthoriz",
    )
    .await;
    socket.write_all(b"ation: Bearer fixture\r\nX-Probe: first\r\nx-probe: second\r\nTransfer-Encoding: chunked\r\nTrailer: X-Proof\r\n\r\n5;name=val").await.unwrap();
    socket.write_all(b"ue\r\nfirst\r\n").await.unwrap();
    timeout(WAIT, uploaded).await.unwrap().unwrap();
    socket
        .write_all(b"5\r\n-last\r\n0\r\nX-Proof: reta")
        .await
        .unwrap();
    socket
        .write_all(
            b"ined\r\n\r\nGET /probe HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
        )
        .await
        .unwrap();
    let responses = String::from_utf8(receive(socket).await).unwrap();
    let success = responses.find("HTTP/1.1 200").unwrap();
    let body = responses.find("upload finalized").unwrap();
    let denial = responses.find("HTTP/1.1 401").unwrap();
    assert!(success < body && body < denial, "{responses}");
    stop.cancel();
    server.await.unwrap().unwrap();
}
