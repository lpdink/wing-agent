use std::{
    fmt::Write as _,
    io,
    net::SocketAddr,
    pin::Pin,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    task::{Context, Poll},
    time::Duration,
};

use axum::{
    Extension, Router,
    body::Body,
    extract::{ConnectInfo, DefaultBodyLimit, Request, State},
    http::{Method, StatusCode, header},
    middleware::{self, Next},
    response::Response,
};
use hyper::{
    body::{Body as HttpBody, Frame, SizeHint},
    server::conn::http1,
};
use hyper_util::{rt::TokioIo, service::TowerToHyperService};
use tokio::{
    io::{AsyncRead, AsyncWrite, ReadBuf},
    net::{TcpListener, TcpStream},
    task::JoinSet,
    time::{Sleep, sleep},
};
use tokio_util::{sync::CancellationToken, task::TaskTracker};

use super::{gzip::GzipJobs, ws::UpgradeOwner};

const KEEP_ALIVE_IDLE: Duration = Duration::from_secs(5);

#[derive(Default)]
pub(super) struct TransportCounts {
    connections: AtomicUsize,
}

impl TransportCounts {
    pub(super) fn samples(&self, output: &mut String) {
        let _ = writeln!(
            output,
            "# TYPE wing_http_connections gauge\nwing_http_connections {}",
            self.connections.load(Ordering::Relaxed)
        );
    }
}

#[derive(Clone, Copy)]
pub(super) struct ListenerAddress(pub SocketAddr);

pub async fn serve(
    listener: TcpListener,
    router: Router,
    stop: CancellationToken,
) -> io::Result<()> {
    serve_with_shutdown(listener, router, stop, Arc::default(), || {}).await
}

pub(super) async fn serve_with_shutdown(
    listener: TcpListener,
    router: Router,
    stop: CancellationToken,
    counts: Arc<TransportCounts>,
    begin_shutdown: impl FnOnce(),
) -> io::Result<()> {
    let background = TaskTracker::new();
    let router = router
        .layer(DefaultBodyLimit::disable())
        .layer(Extension(GzipJobs(background.clone())))
        .layer(Extension(ListenerAddress(listener.local_addr()?)))
        .layer(middleware::from_fn_with_state(stop.clone(), dispatch));
    let mut connections = JoinSet::new();
    let mut result = loop {
        tokio::select! {
            biased;
            () = stop.cancelled() => break Ok(()),
            result = connections.join_next(), if !connections.is_empty() => {
                if let Some(Err(error)) = result {
                    break Err(io::Error::other(error));
                }
            }
            accepted = listener.accept() => match accepted {
                Ok((socket, peer)) => {
                    counts.connections.fetch_add(1, Ordering::Relaxed);
                    let socket = HttpSocket {
                        socket,
                        counts: counts.clone(),
                        state: Arc::default(),
                        keep_alive: None,
                    };
                    connections.spawn(serve_connection(socket, peer, router.clone(), stop.clone(), background.clone()));
                }
                Err(error) if matches!(error.kind(), io::ErrorKind::Interrupted | io::ErrorKind::ConnectionAborted | io::ErrorKind::ConnectionReset) => {},
                Err(error) => break Err(error),
            },
        }
    };
    begin_shutdown();
    drop(listener);
    stop.cancel();
    while let Some(connection) = connections.join_next().await {
        result = result.and(connection.map_err(io::Error::other));
    }
    background.close();
    background.wait().await;
    result
}

#[derive(Default)]
struct Exchange {
    request_started: AtomicBool,
    response_finished: AtomicBool,
}

async fn serve_connection(
    socket: HttpSocket,
    peer: SocketAddr,
    router: Router,
    stop: CancellationToken,
    upgrades: TaskTracker,
) {
    let state = socket.state.clone();
    let upgrade = UpgradeOwner::new(stop.clone(), upgrades.clone());
    let router = router
        .layer(Extension(ConnectInfo(peer)))
        .layer(Extension(upgrade.clone()))
        .layer(Extension(state.clone()));
    let connection = http1::Builder::new()
        .header_read_timeout(None)
        .serve_connection(TokioIo::new(socket), TowerToHyperService::new(router))
        .with_upgrades();
    tokio::pin!(connection);
    let result = tokio::select! {
        biased;
        result = &mut connection => result,
        () = stop.cancelled() => {
            if !state.request_started.load(Ordering::Relaxed) {
                return;
            }
            connection.as_mut().graceful_shutdown();
            connection.await
        }
    };
    if let Err(error) = result {
        tracing::debug!(?error, "HTTP connection closed");
        return;
    }
    if let Some(job) = upgrade.take() {
        // Once upgraded, cleanup belongs to the upgrade tracker.
        drop(upgrades.spawn(job));
    }
}

async fn dispatch(
    State(stop): State<CancellationToken>,
    mut request: Request,
    next: Next,
) -> Response {
    if stop.is_cancelled() {
        let mut response = super::error_response(
            StatusCode::SERVICE_UNAVAILABLE,
            None,
            Some("gateway is shutting down"),
        );
        response
            .headers_mut()
            .insert(header::CONNECTION, "close".parse().unwrap());
        return response;
    }
    let state = request
        .extensions()
        .get::<Arc<Exchange>>()
        .cloned()
        .expect("owned HTTP connection");
    state.request_started.store(true, Ordering::Relaxed);
    state.response_finished.store(false, Ordering::Relaxed);
    if request.method() == Method::POST && request.uri().path() == "/api/session/send" {
        request.extensions_mut().insert(stop.clone());
    }
    let response = next.run(request).await;
    if response.status() == StatusCode::SWITCHING_PROTOCOLS {
        return response;
    }
    response.map(|body| {
        on_body_complete(body, move || {
            state.response_finished.store(true, Ordering::Relaxed);
        })
    })
}

struct HttpSocket {
    socket: TcpStream,
    counts: Arc<TransportCounts>,
    state: Arc<Exchange>,
    keep_alive: Option<Pin<Box<Sleep>>>,
}

impl Drop for HttpSocket {
    fn drop(&mut self) {
        self.counts.connections.fetch_sub(1, Ordering::Relaxed);
    }
}

impl AsyncRead for HttpSocket {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let result = Pin::new(&mut self.socket).poll_read(cx, buf);
        if result.is_ready() {
            self.keep_alive = None;
            self.state.response_finished.store(false, Ordering::Relaxed);
        } else if self.state.response_finished.load(Ordering::Relaxed)
            && self
                .keep_alive
                .as_mut()
                .is_some_and(|idle| idle.as_mut().poll(cx).is_ready())
        {
            return Poll::Ready(Ok(()));
        }
        result
    }
}

impl AsyncWrite for HttpSocket {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        data: &[u8],
    ) -> Poll<io::Result<usize>> {
        self.keep_alive = None;
        Pin::new(&mut self.socket).poll_write(cx, data)
    }

    fn is_write_vectored(&self) -> bool {
        self.socket.is_write_vectored()
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        data: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        self.keep_alive = None;
        Pin::new(&mut self.socket).poll_write_vectored(cx, data)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let result = Pin::new(&mut self.socket).poll_flush(cx);
        // Like Uvicorn, arm only after a response, and disarm when any new bytes arrive.
        if matches!(result, Poll::Ready(Ok(())))
            && self.state.response_finished.load(Ordering::Relaxed)
        {
            let idle = self
                .keep_alive
                .get_or_insert_with(|| Box::pin(sleep(KEEP_ALIVE_IDLE)));
            let _ = idle.as_mut().poll(cx);
        }
        result
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.socket).poll_shutdown(cx)
    }
}

pub(super) fn on_body_complete(body: Body, done: impl FnOnce() + Send + Unpin + 'static) -> Body {
    if body.is_end_stream() {
        done();
        body
    } else {
        Body::new(ObservedBody {
            body,
            done: Some(done),
        })
    }
}

struct ObservedBody<F: FnOnce()> {
    body: Body,
    done: Option<F>,
}

impl<F: FnOnce() + Unpin> HttpBody for ObservedBody<F> {
    type Data = axum::body::Bytes;
    type Error = axum::Error;

    fn is_end_stream(&self) -> bool {
        self.body.is_end_stream()
    }
    fn size_hint(&self) -> SizeHint {
        self.body.size_hint()
    }
    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
        let frame = Pin::new(&mut self.body).poll_frame(cx);
        if matches!(frame, Poll::Ready(None | Some(Err(_))))
            && let Some(done) = self.done.take()
        {
            done();
        }
        frame
    }
}

impl<F: FnOnce()> Drop for ObservedBody<F> {
    fn drop(&mut self) {
        if let Some(done) = self.done.take() {
            done();
        }
    }
}

#[cfg(test)]
mod tests {
    use axum::routing::{get, post};
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        sync::oneshot,
        task::JoinHandle,
    };

    use super::*;

    struct RequestDrop(Option<oneshot::Sender<()>>);

    impl Drop for RequestDrop {
        fn drop(&mut self) {
            let _ = self.0.take().unwrap().send(());
        }
    }

    struct ActiveRequest {
        stop: CancellationToken,
        release: oneshot::Sender<()>,
        dropped: oneshot::Receiver<()>,
        socket: TcpStream,
        server: JoinHandle<io::Result<()>>,
    }

    async fn start_request() -> ActiveRequest {
        let (entered_tx, entered_rx) = oneshot::channel();
        let (release, release_rx) = oneshot::channel();
        let (dropped_tx, dropped) = oneshot::channel();
        let controls = std::sync::Arc::new(std::sync::Mutex::new(Some((
            entered_tx, release_rx, dropped_tx,
        ))));
        let router = Router::new().route(
            "/hold",
            get(move || async move {
                let (entered, release, dropped) = controls.lock().unwrap().take().unwrap();
                let _guard = RequestDrop(Some(dropped));
                entered.send(()).unwrap();
                let _ = release.await;
                "settled"
            }),
        );
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let address = listener.local_addr().unwrap();
        let stop = CancellationToken::new();
        let server = tokio::spawn(serve(listener, router, stop.clone()));
        let mut socket = TcpStream::connect(address).await.unwrap();
        socket
            .write_all(b"GET /hold HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(5), entered_rx)
            .await
            .unwrap()
            .unwrap();
        ActiveRequest {
            stop,
            release,
            dropped,
            socket,
            server,
        }
    }

    #[tokio::test]
    async fn shutdown_drains_active_request() {
        let ActiveRequest {
            stop,
            release,
            mut dropped,
            mut socket,
            server,
            ..
        } = start_request().await;
        stop.cancel();
        release.send(()).unwrap();
        server.await.unwrap().unwrap();
        dropped.try_recv().unwrap();
        let mut response = String::new();
        socket.read_to_string(&mut response).await.unwrap();
        assert!(response.starts_with("HTTP/1.1 200"));
        assert!(response.ends_with("settled"));
    }

    #[tokio::test]
    async fn ingress_distinguishes_empty_fixed_and_chunked_bodies() {
        use http_body_util::BodyExt;

        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let address = listener.local_addr().unwrap();
        let stop = CancellationToken::new();
        let server = tokio::spawn(serve(
            listener,
            Router::new().route(
                "/",
                axum::routing::any(|request: Request| async move {
                    let body = request.into_body();
                    let ended = body.is_end_stream();
                    let size = body.size_hint().exact();
                    let payload = body.collect().await.unwrap().to_bytes();
                    format!("{ended}:{size:?}:{}", String::from_utf8_lossy(&payload))
                }),
            ),
            stop.clone(),
        ));
        for (request, expected) in [
            (
                "GET / HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
                "true:Some(0):",
            ),
            (
                "POST / HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\nContent-Length: 4\r\n\r\ndata",
                "false:Some(4):data",
            ),
            (
                "POST / HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\nTransfer-Encoding: chunked\r\n\r\n2\r\nda\r\n2\r\nta\r\n0\r\n\r\n",
                "false:None:data",
            ),
        ] {
            let mut socket = TcpStream::connect(address).await.unwrap();
            socket.write_all(request.as_bytes()).await.unwrap();
            let mut response = String::new();
            socket.read_to_string(&mut response).await.unwrap();
            assert!(response.ends_with(expected), "{response}");
        }
        stop.cancel();
        server.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn shutdown_drains_an_active_upload_or_releases_it_on_peer_disconnect() {
        use http_body_util::BodyExt;
        use tokio::time::timeout;

        let wait = Duration::from_secs(5);
        for finish_upload in [true, false] {
            let (entered, reading) = oneshot::channel();
            let (finished, committed) = oneshot::channel();
            let (dropped, released) = oneshot::channel();
            let controls = Arc::new(std::sync::Mutex::new(Some((entered, finished, dropped))));
            let router = Router::new().route(
                "/work",
                post(move |request: Request| async move {
                    let (entered, finished, dropped) = controls.lock().unwrap().take().unwrap();
                    let _guard = RequestDrop(Some(dropped));
                    let mut body = request.into_body();
                    let first = body.frame().await.unwrap().unwrap().into_data().unwrap();
                    assert_eq!(first, "x");
                    entered.send(()).unwrap();
                    match body.collect().await {
                        Ok(rest) => {
                            let bytes = rest.to_bytes();
                            finished.send(bytes.clone()).unwrap();
                            (StatusCode::OK, bytes)
                        }
                        Err(_) => (StatusCode::BAD_REQUEST, axum::body::Bytes::new()),
                    }
                }),
            );
            let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
            let address = listener.local_addr().unwrap();
            let stop = CancellationToken::new();
            let (closing, shutdown_started) = oneshot::channel();
            let server = tokio::spawn(serve_with_shutdown(
                listener,
                router,
                stop.clone(),
                Arc::default(),
                || {
                    closing.send(()).unwrap();
                },
            ));
            let mut upload = TcpStream::connect(address).await.unwrap();
            upload
                .write_all(b"POST /work HTTP/1.1\r\nHost: localhost\r\nContent-Length: 2\r\n\r\nx")
                .await
                .unwrap();
            timeout(wait, reading).await.unwrap().unwrap();
            stop.cancel();
            timeout(wait, shutdown_started).await.unwrap().unwrap();
            assert!(
                timeout(Duration::from_millis(50), upload.read_u8())
                    .await
                    .is_err()
            );
            if finish_upload {
                upload.write_all(b"y").await.unwrap();
                assert_eq!(timeout(wait, committed).await.unwrap().unwrap(), "y");
                let mut response = String::new();
                timeout(wait, upload.read_to_string(&mut response))
                    .await
                    .unwrap()
                    .unwrap();
                assert!(response.starts_with("HTTP/1.1 200") && response.ends_with('y'));
            } else {
                drop(upload);
                assert!(timeout(wait, committed).await.unwrap().is_err());
            }
            timeout(wait, released).await.unwrap().unwrap();
            timeout(wait, server).await.unwrap().unwrap().unwrap();
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn shutdown_joins_an_upgraded_driver_and_its_child() {
        use axum::{body::Body, extract::Request};
        use tokio::time::timeout;
        use tokio_tungstenite::{
            connect_async, tungstenite::handshake::server::create_response_with_body,
        };

        use crate::boundary::config::Paths;
        use crate::platform::{
            AccessMode, AuthPolicy, DEFAULT_HOST, InstanceLock, LockError, RequestPolicy,
            app_router,
        };

        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths {
            core: tmp.path().join("core"),
            sessions: tmp.path().join("sessions"),
        };
        let lock = InstanceLock::acquire(&paths, DEFAULT_HOST, 0).unwrap();
        let (driving, upgraded) = oneshot::channel();
        let (started, entered) = oneshot::channel();
        let (release, blocked) = oneshot::channel();
        let controls =
            std::sync::Arc::new(std::sync::Mutex::new(Some((driving, started, blocked))));
        let routes = Router::new().route(
            "/ws/term",
            get(
                move |Extension(owner): Extension<UpgradeOwner>, mut request: Request| {
                    let controls = controls.clone();
                    async move {
                        let response = create_response_with_body(&request, Body::empty).unwrap();
                        let (driving, started, blocked) = controls.lock().unwrap().take().unwrap();
                        owner
                            .register(&mut request, move |socket, stop| async move {
                                driving.send(()).unwrap();
                                stop.cancelled().await;
                                tokio::spawn(async move {
                                    started.send(()).unwrap();
                                    blocked.await.unwrap();
                                    drop(socket);
                                })
                                .await
                                .unwrap();
                            })
                            .unwrap();
                        response
                    }
                },
            ),
        );
        let listener = TcpListener::bind((DEFAULT_HOST, 0)).await.unwrap();
        let address = listener.local_addr().unwrap();
        let stop = CancellationToken::new();
        let policy = RequestPolicy::new(
            DEFAULT_HOST.into(),
            vec![],
            std::sync::Arc::new(|| {
                Ok(AccessMode::Operational(std::sync::Arc::new(
                    AuthPolicy::default(),
                )))
            }),
        );
        let router = app_router(policy, stop.clone(), vec![routes]);
        let gateway_stop = stop.clone();
        let server = tokio::spawn(async move {
            let _lock = lock;
            serve(listener, router, gateway_stop).await
        });
        let wait = Duration::from_secs(5);
        let (_client, _) = timeout(wait, connect_async(format!("ws://{address}/ws/term")))
            .await
            .unwrap()
            .unwrap();
        timeout(wait, upgraded).await.unwrap().unwrap();
        stop.cancel();
        timeout(wait, entered).await.unwrap().unwrap();
        assert!(!server.is_finished());
        assert!(matches!(
            InstanceLock::acquire(&paths, DEFAULT_HOST, 0),
            Err(LockError::Occupied(_))
        ));
        release.send(()).unwrap();
        timeout(wait, server).await.unwrap().unwrap().unwrap();
        assert!(InstanceLock::acquire(&paths, DEFAULT_HOST, 0).is_ok());
    }
}

#[cfg(test)]
#[path = "http_tcp_tests.rs"]
mod tcp_tests;
