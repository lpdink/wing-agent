use std::{
    io,
    net::SocketAddr,
    pin::Pin,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    task::{Context, Poll},
    time::Duration,
};

use axum::{
    Extension, Router,
    body::Body,
    extract::{ConnectInfo, Request},
    middleware,
};
use hyper::{
    body::{Body as HttpBody, Frame, SizeHint},
    server::conn::http1,
};
use hyper_util::{
    rt::{TokioIo, TokioTimer},
    service::TowerToHyperService,
};
use tokio::{
    io::{AsyncRead, AsyncWrite, ReadBuf},
    net::{TcpListener, TcpStream},
    task::JoinSet,
    time::{Instant, Sleep, sleep, timeout_at},
};
use tokio_util::{sync::CancellationToken, task::TaskTracker};

use super::ws::UpgradeOwner;

const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Clone, Copy)]
struct ConnectionLimits {
    http: usize,
    head: Duration,
    body_idle: Duration,
    write_idle: Duration,
}

impl Default for ConnectionLimits {
    fn default() -> Self {
        Self {
            http: 512,
            head: Duration::from_secs(30),
            body_idle: Duration::from_secs(30),
            write_idle: Duration::from_secs(30),
        }
    }
}

#[derive(Clone, Copy)]
pub(super) struct ListenerAddress(pub SocketAddr);

pub async fn serve(
    listener: TcpListener,
    router: Router,
    stop: CancellationToken,
) -> io::Result<()> {
    serve_with_shutdown(listener, router, stop, || {}).await
}

pub(super) async fn serve_with_shutdown(
    listener: TcpListener,
    router: Router,
    stop: CancellationToken,
    begin_shutdown: impl FnOnce(),
) -> io::Result<()> {
    serve_owned(
        listener,
        router,
        stop,
        SHUTDOWN_TIMEOUT,
        ConnectionLimits::default(),
        begin_shutdown,
    )
    .await
}

#[cfg(test)]
async fn serve_with_timeout(
    listener: TcpListener,
    router: Router,
    stop: CancellationToken,
    grace: Duration,
) -> io::Result<()> {
    serve_owned(
        listener,
        router,
        stop,
        grace,
        ConnectionLimits::default(),
        || {},
    )
    .await
}

async fn serve_owned(
    listener: TcpListener,
    router: Router,
    stop: CancellationToken,
    grace: Duration,
    limits: ConnectionLimits,
    begin_shutdown: impl FnOnce(),
) -> io::Result<()> {
    let router = router
        .layer(Extension(ListenerAddress(listener.local_addr()?)))
        .layer(middleware::map_request(
            move |request: Request| async move {
                request.map(|body| {
                    Body::new(ReadingBody {
                        body,
                        idle: IdleDeadline::new(limits.body_idle),
                    })
                })
            },
        ));
    let mut connections = JoinSet::new();
    let upgrades = TaskTracker::new();
    let accepting = loop {
        tokio::select! {
            biased;
            () = stop.cancelled() => break Ok(()),
            result = connections.join_next(), if !connections.is_empty() => {
                if let Some(Err(error)) = result {
                    break Err(io::Error::other(error));
                }
            }
            result = listener.accept(), if connections.len() < limits.http => match result {
                Ok((socket, peer)) => {
                    connections.spawn(serve_connection(socket, peer, router.clone(), stop.clone(), upgrades.clone(), limits));
                }
                Err(error) if matches!(error.kind(), io::ErrorKind::Interrupted | io::ErrorKind::ConnectionAborted | io::ErrorKind::ConnectionReset) => {},
                Err(error) => break Err(error),
            }
        }
    };
    begin_shutdown();
    drop(listener);
    stop.cancel();

    let deadline = Instant::now() + grace;
    let drained = timeout_at(deadline, async {
        let mut result = Ok(());
        while let Some(connection) = connections.join_next().await {
            if let Err(error) = connection {
                result = Err(io::Error::other(error));
            }
        }
        result
    })
    .await;
    let result = match drained {
        Ok(result) => accepting.and(result),
        Err(_) => {
            connections.shutdown().await;
            accepting.and(Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "HTTP shutdown timed out",
            )))
        }
    };
    upgrades.close();
    if timeout_at(deadline, upgrades.wait()).await.is_err() {
        super::logging::report(format_args!(
            "WebSocket shutdown timed out; waiting for active upgrades to finish cleanup"
        ));
        upgrades.wait().await;
        return result.and(Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "WebSocket shutdown timed out",
        )));
    }
    result
}

async fn serve_connection(
    socket: TcpStream,
    peer: SocketAddr,
    router: Router,
    stop: CancellationToken,
    upgrades: TaskTracker,
    limits: ConnectionLimits,
) {
    let upgrade = UpgradeOwner::new(stop.clone(), upgrades.clone());
    let router = router
        .layer(Extension(ConnectInfo(peer)))
        .layer(Extension(upgrade.clone()));
    let upgraded = Arc::new(AtomicBool::new(false));
    let socket = WritingSocket {
        socket,
        upgraded: upgraded.clone(),
        idle: IdleDeadline::new(limits.write_idle),
    };
    let connection = http1::Builder::new()
        .timer(TokioTimer::new())
        .header_read_timeout(limits.head)
        .serve_connection(TokioIo::new(socket), TowerToHyperService::new(router))
        .with_upgrades();
    tokio::pin!(connection);
    let result = tokio::select! {
        result = &mut connection => result,
        () = stop.cancelled() => {
            connection.as_mut().graceful_shutdown();
            connection.await
        }
    };
    if let Err(error) = result {
        tracing::debug!(?error, "HTTP connection closed");
        return;
    }
    upgraded.store(true, Ordering::Relaxed);
    if let Some(job) = upgrade.take() {
        // HTTP can abort while draining. Once upgraded, cleanup belongs to the upgrade tracker.
        drop(upgrades.spawn(job));
    }
}

struct IdleDeadline {
    limit: Duration,
    waiting: Option<Pin<Box<Sleep>>>,
}

impl IdleDeadline {
    fn new(limit: Duration) -> Self {
        Self {
            limit,
            waiting: None,
        }
    }

    fn reset(&mut self) {
        self.waiting = None;
    }

    fn expired(&mut self, cx: &mut Context<'_>) -> bool {
        self.waiting
            .get_or_insert_with(|| Box::pin(sleep(self.limit)))
            .as_mut()
            .poll(cx)
            .is_ready()
    }
}

struct ReadingBody {
    body: Body,
    idle: IdleDeadline,
}

impl HttpBody for ReadingBody {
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
        match Pin::new(&mut self.body).poll_frame(cx) {
            frame @ Poll::Ready(_) => {
                self.idle.reset();
                frame
            }
            Poll::Pending if self.idle.expired(cx) => {
                self.body = Body::empty();
                Poll::Ready(Some(Err(axum::Error::new(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "request body timed out waiting for data",
                )))))
            }
            Poll::Pending => Poll::Pending,
        }
    }
}

struct WritingSocket<T> {
    socket: T,
    upgraded: Arc<AtomicBool>,
    idle: IdleDeadline,
}

impl<T: AsyncRead + Unpin> AsyncRead for WritingSocket<T> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.socket).poll_read(cx, buf)
    }
}

impl<T> WritingSocket<T> {
    fn check_progress<R>(
        &mut self,
        cx: &mut Context<'_>,
        result: Poll<io::Result<R>>,
    ) -> Poll<io::Result<R>> {
        match result {
            ready @ Poll::Ready(_) => {
                self.idle.reset();
                ready
            }
            Poll::Pending if !self.upgraded.load(Ordering::Relaxed) && self.idle.expired(cx) => {
                Poll::Ready(Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "HTTP peer stopped reading the response",
                )))
            }
            Poll::Pending => Poll::Pending,
        }
    }
}

impl<T: AsyncWrite + Unpin> AsyncWrite for WritingSocket<T> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        data: &[u8],
    ) -> Poll<io::Result<usize>> {
        let written = Pin::new(&mut self.socket).poll_write(cx, data);
        self.check_progress(cx, written)
    }

    fn is_write_vectored(&self) -> bool {
        self.socket.is_write_vectored()
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        data: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        let written = Pin::new(&mut self.socket).poll_write_vectored(cx, data);
        self.check_progress(cx, written)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let flushed = Pin::new(&mut self.socket).poll_flush(cx);
        self.check_progress(cx, flushed)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.socket).poll_shutdown(cx)
    }
}

#[cfg(test)]
mod tests {
    use std::net::SocketAddr;

    use axum::{
        body::Bytes,
        routing::{get, post},
    };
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
        address: SocketAddr,
        stop: CancellationToken,
        release: oneshot::Sender<()>,
        dropped: oneshot::Receiver<()>,
        socket: TcpStream,
        server: JoinHandle<io::Result<()>>,
    }

    async fn start_request(grace: Duration) -> ActiveRequest {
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
        let server = tokio::spawn(serve_with_timeout(listener, router, stop.clone(), grace));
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
            address,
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
        } = start_request(Duration::from_secs(5)).await;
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
    async fn shutdown_timeout_joins_connection_before_returning() {
        let ActiveRequest {
            address,
            stop,
            release,
            mut dropped,
            mut socket,
            server,
        } = start_request(Duration::ZERO).await;
        stop.cancel();
        let error = server.await.unwrap().unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        dropped.try_recv().unwrap();
        assert!(release.send(()).is_err());
        assert_eq!(socket.read(&mut [0]).await.unwrap(), 0);
        assert!(TcpListener::bind(address).await.is_ok());
    }

    #[tokio::test]
    async fn incomplete_headers_and_keepalive_idle_release_the_only_http_slot() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let address = listener.local_addr().unwrap();
        let stop = CancellationToken::new();
        let server = tokio::spawn(serve_owned(
            listener,
            Router::new().route("/", get(|| async { "ready" })),
            stop.clone(),
            SHUTDOWN_TIMEOUT,
            ConnectionLimits {
                http: 1,
                head: Duration::from_millis(400),
                ..Default::default()
            },
            || {},
        ));
        let mut partial = TcpStream::connect(address).await.unwrap();
        partial.write_all(b"GET / HTTP/1.1\r\nHost:").await.unwrap();
        let mut queued = TcpStream::connect(address).await.unwrap();
        queued
            .write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .await
            .unwrap();
        assert!(
            tokio::time::timeout(Duration::from_millis(30), queued.read(&mut [0]))
                .await
                .is_err(),
            "an HTTP task was accepted above capacity"
        );
        let mut result = String::new();
        tokio::time::timeout(Duration::from_secs(5), queued.read_to_string(&mut result))
            .await
            .unwrap()
            .unwrap();
        assert!(result.starts_with("HTTP/1.1 200") && result.ends_with("ready"));
        assert_eq!(partial.read(&mut [0]).await.unwrap(), 0);
        stop.cancel();
        server.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn stalled_request_body_expires_and_an_active_handler_stays_open() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let address = listener.local_addr().unwrap();
        let stop = CancellationToken::new();
        let (entered, inside) = oneshot::channel();
        let (release, proceed) = oneshot::channel();
        let hold = std::sync::Mutex::new(Some((entered, proceed)));
        let hold = std::sync::Arc::new(hold);
        let router = Router::new()
            .route("/upload", post(|body: Bytes| async move { body }))
            .route(
                "/work",
                get(move || async move {
                    let (entered, proceed) = hold.lock().unwrap().take().unwrap();
                    entered.send(()).unwrap();
                    proceed.await.unwrap();
                    "finished"
                }),
            );
        let server = tokio::spawn(serve_owned(
            listener,
            router,
            stop.clone(),
            SHUTDOWN_TIMEOUT,
            ConnectionLimits {
                http: 2,
                head: Duration::from_millis(100),
                body_idle: Duration::from_millis(200),
                ..Default::default()
            },
            || {},
        ));
        let mut active = TcpStream::connect(address).await.unwrap();
        active
            .write_all(b"GET /work HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(5), inside)
            .await
            .unwrap()
            .unwrap();
        let mut upload = TcpStream::connect(address).await.unwrap();
        upload.write_all(b"POST /upload HTTP/1.1\r\nHost: localhost\r\nContent-Length: 10\r\nConnection: close\r\n\r\nx").await.unwrap();
        let mut response = String::new();
        tokio::time::timeout(Duration::from_secs(5), upload.read_to_string(&mut response))
            .await
            .unwrap()
            .unwrap();
        assert!(
            response.starts_with("HTTP/1.1 400")
                && response.contains("request body timed out waiting for data"),
            "{response}"
        );
        release.send(()).unwrap();
        response.clear();
        active.read_to_string(&mut response).await.unwrap();
        assert!(response.starts_with("HTTP/1.1 200") && response.ends_with("finished"));
        stop.cancel();
        server.await.unwrap().unwrap();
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
    async fn a_response_without_socket_progress_releases_its_http_slot() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let address = listener.local_addr().unwrap();
        let stop = CancellationToken::new();
        let entering = std::sync::Arc::new(tokio::sync::Notify::new());
        let entered = entering.clone();
        let router = Router::new().route("/", get(|| async { "ready" })).route(
            "/stream",
            get(move || async move {
                entered.notify_one();
                let chunk = Bytes::from_static(&[b'x'; 16384]);
                Body::from_stream(futures_util::stream::repeat(Ok::<
                    _,
                    std::convert::Infallible,
                >(chunk)))
            }),
        );
        let server = tokio::spawn(serve_owned(
            listener,
            router,
            stop.clone(),
            SHUTDOWN_TIMEOUT,
            ConnectionLimits {
                http: 1,
                write_idle: Duration::from_millis(150),
                ..Default::default()
            },
            || {},
        ));
        let mut stalled = TcpStream::connect(address).await.unwrap();
        stalled
            .write_all(b"GET /stream HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(5), entering.notified())
            .await
            .unwrap();
        let mut queued = TcpStream::connect(address).await.unwrap();
        queued
            .write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
            .await
            .unwrap();
        let mut response = String::new();
        tokio::time::timeout(Duration::from_secs(5), queued.read_to_string(&mut response))
            .await
            .unwrap()
            .unwrap();
        assert!(response.starts_with("HTTP/1.1 200") && response.ends_with("ready"));
        stop.cancel();
        server.await.unwrap().unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn upgraded_driver_joins_its_child_even_after_the_http_deadline() {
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
        let mut server = tokio::spawn(async move {
            let _lock = lock;
            serve_with_timeout(listener, router, gateway_stop, Duration::ZERO).await
        });
        let wait = Duration::from_secs(5);
        let (_client, _) = timeout(wait, connect_async(format!("ws://{address}/ws/term")))
            .await
            .unwrap()
            .unwrap();
        timeout(wait, upgraded).await.unwrap().unwrap();
        stop.cancel();
        timeout(wait, entered).await.unwrap().unwrap();
        assert!(
            timeout(Duration::from_millis(20), &mut server)
                .await
                .is_err()
        );
        assert!(matches!(
            InstanceLock::acquire(&paths, DEFAULT_HOST, 0),
            Err(LockError::Occupied(_))
        ));
        release.send(()).unwrap();
        assert_eq!(
            timeout(wait, server)
                .await
                .unwrap()
                .unwrap()
                .unwrap_err()
                .kind(),
            io::ErrorKind::TimedOut
        );
        assert!(InstanceLock::acquire(&paths, DEFAULT_HOST, 0).is_ok());
    }
}
