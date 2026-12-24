use std::{
    collections::HashMap,
    fmt::Write as _,
    io,
    net::SocketAddr,
    pin::Pin,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    },
    task::{Context, Poll},
    time::Duration,
};

use axum::{
    Extension, Router,
    body::Body,
    extract::{ConnectInfo, Request, State},
    http::{Method, StatusCode, header},
    middleware::{self, Next},
    response::Response,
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
    sync::{Notify, OwnedSemaphorePermit, Semaphore},
    task::{Id, JoinSet},
    time::{Instant, Sleep, sleep, sleep_until, timeout_at},
};
use tokio_util::{
    sync::{CancellationToken, WaitForCancellationFutureOwned},
    task::TaskTracker,
};

use super::ws::UpgradeOwner;

// Extra sockets classify one request when the normal budget is occupied.
const CONTROL_SOCKETS: usize = 16;
const CLASSIFY_TIMEOUT: Duration = Duration::from_secs(2);
const PRESSURE_IDLE: Duration = Duration::from_secs(1);
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Clone)]
struct ConnectionLimits {
    http: usize,
    data: usize,
    head: Duration,
    body_idle: Duration,
    write_idle: Duration,
    counts: Arc<TransportCounts>,
}

impl Default for ConnectionLimits {
    fn default() -> Self {
        Self {
            http: 512,
            data: 480,
            head: Duration::from_secs(30),
            body_idle: Duration::from_secs(30),
            write_idle: Duration::from_secs(30),
            counts: Arc::default(),
        }
    }
}

#[derive(Default)]
pub(super) struct TransportCounts {
    connections: AtomicUsize,
    refused: AtomicU64,
    reclaimed: AtomicU64,
    headers: AtomicU64,
    body: AtomicU64,
    writes: AtomicU64,
}

impl TransportCounts {
    pub(super) fn samples(&self, output: &mut String) {
        let _ = writeln!(
            output,
            "# TYPE wing_http_connections gauge\nwing_http_connections {}\n# TYPE wing_http_admission_rejections_total counter\nwing_http_admission_rejections_total {}\n# TYPE wing_http_transport_timeouts_total counter",
            self.connections.load(Ordering::Relaxed),
            self.refused.load(Ordering::Relaxed)
        );
        let _ = writeln!(
            output,
            "# TYPE wing_http_pressure_reclaims_total counter\nwing_http_pressure_reclaims_total {}",
            self.reclaimed.load(Ordering::Relaxed)
        );
        for (phase, count) in [
            ("headers", &self.headers),
            ("request_body", &self.body),
            ("response_write", &self.writes),
        ] {
            let _ = writeln!(
                output,
                "wing_http_transport_timeouts_total{{phase=\"{phase}\"}} {}",
                count.load(Ordering::Relaxed)
            );
        }
    }
}

struct OpenConnection {
    counts: Arc<TransportCounts>,
    _socket: OwnedSemaphorePermit,
}

impl Drop for OpenConnection {
    fn drop(&mut self) {
        self.counts.connections.fetch_sub(1, Ordering::Relaxed);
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
    serve_owned(
        listener,
        router,
        stop,
        SHUTDOWN_TIMEOUT,
        ConnectionLimits {
            counts,
            ..Default::default()
        },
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
    let normal = Arc::new(Semaphore::new(limits.http));
    let socket_cap = limits.http + CONTROL_SOCKETS;
    let sockets = Arc::new(Semaphore::new(socket_cap));
    let router = router
        .layer(Extension(ListenerAddress(listener.local_addr()?)))
        .layer(middleware::from_fn_with_state(
            Ingress {
                normal: normal.clone(),
                data: Arc::new(Semaphore::new(limits.data.min(limits.http))),
                feedback: Arc::new(Semaphore::new(8)),
                stop: stop.clone(),
                body_idle: limits.body_idle,
                counts: limits.counts.clone(),
            },
            admit,
        ));
    let mut connections = JoinSet::new();
    let mut activity = HashMap::<Id, Arc<ConnectionActivity>>::new();
    let changed = Arc::new(Notify::new());
    let upgrades = TaskTracker::new();
    let accepting = loop {
        tokio::select! {
            biased;
            () = stop.cancelled() => break Ok(()),
            result = connections.join_next_with_id(), if !connections.is_empty() => {
                match result {
                    Some(Ok((id, ()))) => { activity.remove(&id); }
                    Some(Err(error)) => break Err(io::Error::other(error)),
                    None => unreachable!("connection set is nonempty"),
                }
            }
            accepted = async {
                let slot = sockets.clone().acquire_owned().await.expect("open socket budget");
                listener.accept().await.map(|(socket, peer)| (socket, peer, slot))
            } => match accepted {
                Ok((socket, peer, slot)) => {
                    let progress = Arc::new(ConnectionActivity::new(changed.clone(), normal.clone().try_acquire_owned().ok()));
                    limits.counts.connections.fetch_add(1, Ordering::Relaxed);
                    let lifetime = OpenConnection { counts: limits.counts.clone(), _socket: slot };
                    let job = connections.spawn(serve_connection(
                        (socket, peer), router.clone(), stop.clone(), upgrades.clone(), limits.clone(), progress.clone(), lifetime,
                    ));
                    activity.insert(job.id(), progress);
                }
                Err(error) if matches!(error.kind(), io::ErrorKind::Interrupted | io::ErrorKind::ConnectionAborted | io::ErrorKind::ConnectionReset) => {},
                Err(error) => break Err(error),
            },
            () = reclaim_under_pressure(&activity, &changed, limits.counts.connections.load(Ordering::Relaxed) == socket_cap), if normal.available_permits() == 0 => {
                limits.counts.reclaimed.fetch_add(1, Ordering::Relaxed);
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

struct ConnectionActivity {
    state: Mutex<Progress>,
    changed: Arc<Notify>,
    reclaim: CancellationToken,
    output_changed: Notify,
    reclaim_requested: AtomicBool,
}

struct Progress {
    normal: Option<OwnedSemaphorePermit>,
    admitted: bool,
    request: bool,
    read: Instant,
    body_wait: Option<Instant>,
    write_wait: Option<Instant>,
}

impl Progress {
    fn idle_since(&self) -> Option<Instant> {
        self.normal.as_ref()?;
        self.write_wait
            .or(self.body_wait)
            .or((!self.request).then_some(self.read))
    }
}

impl ConnectionActivity {
    fn new(changed: Arc<Notify>, normal: Option<OwnedSemaphorePermit>) -> Self {
        Self {
            state: Mutex::new(Progress {
                normal,
                admitted: false,
                request: false,
                read: Instant::now(),
                body_wait: None,
                write_wait: None,
            }),
            changed,
            reclaim: CancellationToken::new(),
            output_changed: Notify::new(),
            reclaim_requested: AtomicBool::new(false),
        }
    }

    fn is_reserve(&self) -> bool {
        self.state.lock().unwrap().normal.is_none()
    }

    async fn promote(&self, ingress: &Ingress) -> bool {
        self.reclaim_requested.store(true, Ordering::Relaxed);
        self.changed.notify_one();
        let limit = tokio::time::sleep(CLASSIFY_TIMEOUT);
        let promoted = tokio::select! {
            permit = ingress.normal.clone().acquire_owned() => {
                self.state.lock().unwrap().normal = Some(permit.expect("open normal socket budget"));
                true
            }
            () = ingress.stop.cancelled() => false,
            () = limit => false,
        };
        self.reclaim_requested.store(false, Ordering::Relaxed);
        promoted
    }

    fn begin(self: &Arc<Self>) -> Option<ActiveHttpRequest> {
        let mut state = self.state.lock().unwrap();
        if self.reclaim.is_cancelled() {
            return None;
        }
        state.admitted = true;
        state.request = true;
        Some(ActiveHttpRequest(self.clone()))
    }

    fn wait_for_io(&self, body: bool, waiting: bool) {
        let mut state = self.state.lock().unwrap();
        let field = if body {
            &mut state.body_wait
        } else {
            &mut state.write_wait
        };
        if waiting && field.is_none() {
            *field = Some(Instant::now());
            self.changed.notify_one();
            if !body {
                self.output_changed.notify_one();
            }
        } else if !waiting && field.take().is_some() && !body {
            self.output_changed.notify_one();
        }
    }

    async fn stalled_output(&self) {
        loop {
            let deadline = self
                .state
                .lock()
                .unwrap()
                .write_wait
                .map(|time| time + PRESSURE_IDLE);
            if let Some(deadline) = deadline {
                if deadline <= Instant::now() {
                    return;
                }
                tokio::select! {
                    () = self.output_changed.notified() => {},
                    () = sleep_until(deadline) => {},
                }
            } else {
                self.output_changed.notified().await;
            }
        }
    }
}

struct ActiveHttpRequest(Arc<ConnectionActivity>);

impl Drop for ActiveHttpRequest {
    fn drop(&mut self) {
        let mut state = self.0.state.lock().unwrap();
        state.request = false;
        state.body_wait = None;
        state.read = Instant::now();
        self.0.changed.notify_one();
    }
}

async fn reclaim_under_pressure(
    connections: &HashMap<Id, Arc<ConnectionActivity>>,
    changed: &Notify,
    reserve_full: bool,
) {
    loop {
        let waiter = connections
            .values()
            .find(|connection| connection.reclaim_requested.load(Ordering::Relaxed));
        if waiter.is_none() && !reserve_full {
            changed.notified().await;
            continue;
        }
        // Wait for a reclaimed socket to actually leave before reclaiming another one.
        if connections
            .values()
            .any(|connection| connection.reclaim.is_cancelled())
        {
            std::future::pending::<()>().await;
        }
        let next = connections
            .values()
            .filter_map(|connection| {
                let since = connection.state.lock().unwrap().idle_since()?;
                Some((since + PRESSURE_IDLE, connection))
            })
            .min_by_key(|(deadline, _)| *deadline);
        if let Some((deadline, connection)) = next {
            if deadline <= Instant::now() {
                let state = connection.state.lock().unwrap();
                if state
                    .idle_since()
                    .is_some_and(|since| since + PRESSURE_IDLE <= Instant::now())
                {
                    if let Some(waiter) = waiter {
                        waiter.reclaim_requested.store(false, Ordering::Relaxed);
                    }
                    connection.reclaim.cancel();
                    return;
                }
                continue;
            }
            tokio::select! {
                () = changed.notified() => {},
                () = sleep_until(deadline) => {},
            }
        } else {
            changed.notified().await;
        }
    }
}

async fn serve_connection(
    (socket, peer): (TcpStream, SocketAddr),
    router: Router,
    stop: CancellationToken,
    upgrades: TaskTracker,
    limits: ConnectionLimits,
    progress: Arc<ConnectionActivity>,
    lifetime: OpenConnection,
) {
    let reserve = progress.is_reserve();
    let upgrade = UpgradeOwner::new(stop.clone(), upgrades.clone());
    let router = router
        .layer(Extension(ConnectInfo(peer)))
        .layer(Extension(upgrade.clone()))
        .layer(Extension(progress.clone()));
    let upgraded = Arc::new(AtomicBool::new(false));
    let socket = WritingSocket {
        socket,
        upgraded: upgraded.clone(),
        idle: IdleDeadline::new(if reserve {
            limits.write_idle.min(CLASSIFY_TIMEOUT)
        } else {
            limits.write_idle
        }),
        _lifetime: lifetime,
        counts: limits.counts.clone(),
        progress: progress.clone(),
    };
    let connection = http1::Builder::new()
        .timer(TokioTimer::new())
        .header_read_timeout(if reserve {
            limits.head.min(CLASSIFY_TIMEOUT)
        } else {
            limits.head
        })
        .keep_alive(!reserve)
        .serve_connection(TokioIo::new(socket), TowerToHyperService::new(router))
        .with_upgrades();
    tokio::pin!(connection);
    let result = tokio::select! {
        biased;
        result = &mut connection => result,
        () = progress.reclaim.cancelled() => return,
        () = stop.cancelled() => {
            if !progress.state.lock().unwrap().admitted {
                return;
            }
            connection.as_mut().graceful_shutdown();
            tokio::select! {
                biased;
                result = &mut connection => result,
                () = progress.stalled_output() => return,
            }
        }
    };
    if let Err(error) = result {
        if error.is_timeout() {
            limits.counts.headers.fetch_add(1, Ordering::Relaxed);
        }
        tracing::debug!(?error, "HTTP connection closed");
        return;
    }
    upgraded.store(true, Ordering::Relaxed);
    if let Some(job) = upgrade.take() {
        // HTTP can abort while draining. Once upgraded, cleanup belongs to the upgrade tracker.
        drop(upgrades.spawn(job));
    }
}

#[derive(Clone)]
struct Ingress {
    normal: Arc<Semaphore>,
    data: Arc<Semaphore>,
    feedback: Arc<Semaphore>,
    stop: CancellationToken,
    body_idle: Duration,
    counts: Arc<TransportCounts>,
}

fn control_path(method: &Method, path: &str) -> bool {
    let path = path
        .strip_prefix("/m/")
        .and_then(|path| path.split_once('/'))
        .map_or(path, |(_, tail)| tail);
    matches!(
        (method, path.trim_start_matches('/')),
        (&Method::GET | &Method::HEAD, "api/health")
            | (&Method::POST, "api/shutdown" | "api/session/interrupt")
    )
}

async fn admit(State(ingress): State<Ingress>, mut request: Request, next: Next) -> Response {
    let unavailable = |detail| {
        let mut response =
            super::error_response(StatusCode::SERVICE_UNAVAILABLE, None, Some(detail));
        response
            .headers_mut()
            .insert(header::CONNECTION, "close".parse().unwrap());
        response
    };
    if ingress.stop.is_cancelled() {
        return unavailable("gateway is shutting down");
    }
    let progress = request
        .extensions()
        .get::<Arc<ConnectionActivity>>()
        .cloned()
        .expect("owned HTTP connection");
    let Some(active) = progress.begin() else {
        return unavailable("HTTP connection reclaimed under pressure");
    };
    let is_send = request.method() == Method::POST && request.uri().path() == "/api/session/send";
    if is_send {
        request.extensions_mut().insert(ingress.stop.clone());
    }
    let controls = control_path(request.method(), request.uri().path());
    let capacity = || {
        ingress.counts.refused.fetch_add(1, Ordering::Relaxed);
        unavailable("HTTP data requests at capacity")
    };
    if progress.is_reserve() && !controls && !is_send && !progress.promote(&ingress).await {
        return capacity();
    }
    // A send on a reserve socket must qualify as feedback regardless of data availability.
    let control_reserve = progress.is_reserve();
    let body_idle = if control_reserve {
        ingress.body_idle.min(CLASSIFY_TIMEOUT)
    } else {
        ingress.body_idle
    };
    let mut request = request.map(|body| {
        Body::new(ReadingBody {
            body,
            idle: IdleDeadline::new(body_idle),
            stopped: Box::pin(ingress.stop.cancelled_owned()),
            counts: ingress.counts.clone(),
            progress,
        })
    });
    let permit = if controls {
        None
    } else if !control_reserve && let Ok(permit) = ingress.data.try_acquire_owned() {
        Some(permit)
    } else if is_send && let Ok(permit) = ingress.feedback.try_acquire_owned() {
        let (parts, body) = request.into_parts();
        let feedback = tokio::time::timeout(
            Duration::from_secs(2),
            axum::body::to_bytes(body, 64 * 1024),
        )
        .await;
        let Ok(Ok(bytes)) = feedback else {
            return capacity();
        };
        let tool_result = serde_json::from_slice::<serde_json::Value>(&bytes).is_ok_and(|input| {
            input
                .get("tool_call_id")
                .and_then(serde_json::Value::as_str)
                .is_some_and(|id| !id.is_empty())
        });
        if !tool_result {
            return capacity();
        }
        request = Request::from_parts(parts, Body::from(bytes));
        Some(permit)
    } else {
        return capacity();
    };
    let response = next.run(request).await;
    response.map(|body| {
        Body::new(AdmittedBody {
            body,
            _permit: permit,
            _active: active,
        })
    })
}

struct AdmittedBody {
    body: Body,
    _permit: Option<OwnedSemaphorePermit>,
    _active: ActiveHttpRequest,
}

impl HttpBody for AdmittedBody {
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
        Pin::new(&mut self.body).poll_frame(cx)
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
    stopped: Pin<Box<WaitForCancellationFutureOwned>>,
    progress: Arc<ConnectionActivity>,
    counts: Arc<TransportCounts>,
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
        if !self.body.is_end_stream() && self.stopped.as_mut().poll(cx).is_ready() {
            self.body = Body::empty();
            return Poll::Ready(Some(Err(axum::Error::new(io::Error::new(
                io::ErrorKind::ConnectionAborted,
                "gateway is shutting down",
            )))));
        }
        let frame = Pin::new(&mut self.body).poll_frame(cx);
        self.progress.wait_for_io(true, frame.is_pending());
        match frame {
            frame @ Poll::Ready(_) => {
                self.idle.reset();
                frame
            }
            Poll::Pending if self.idle.expired(cx) => {
                self.counts.body.fetch_add(1, Ordering::Relaxed);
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

impl Drop for ReadingBody {
    fn drop(&mut self) {
        self.progress.wait_for_io(true, false);
    }
}

struct WritingSocket<T> {
    socket: T,
    upgraded: Arc<AtomicBool>,
    idle: IdleDeadline,
    _lifetime: OpenConnection,
    counts: Arc<TransportCounts>,
    progress: Arc<ConnectionActivity>,
}

impl<T: AsyncRead + Unpin> AsyncRead for WritingSocket<T> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let before = buf.filled().len();
        let read = Pin::new(&mut self.socket).poll_read(cx, buf);
        if !self.upgraded.load(Ordering::Relaxed) && read.is_ready() && buf.filled().len() > before
        {
            self.progress.state.lock().unwrap().read = Instant::now();
        }
        read
    }
}

impl<T> WritingSocket<T> {
    fn check_progress<R>(
        &mut self,
        cx: &mut Context<'_>,
        result: Poll<io::Result<R>>,
    ) -> Poll<io::Result<R>> {
        if self.upgraded.load(Ordering::Relaxed) {
            return result;
        }
        self.progress.wait_for_io(false, result.is_pending());
        match result {
            ready @ Poll::Ready(_) => {
                self.idle.reset();
                ready
            }
            Poll::Pending if self.idle.expired(cx) => {
                self.counts.writes.fetch_add(1, Ordering::Relaxed);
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

    #[tokio::test]
    async fn data_capacity_preserves_health_and_feedback_until_shutdown() {
        let (entered, active) = oneshot::channel();
        let (release, continue_work) = oneshot::channel();
        let controls = std::sync::Arc::new(std::sync::Mutex::new(Some((entered, continue_work))));
        let ordinary = Router::new().route(
            "/work",
            get(move || async move {
                let (entered, continue_work) = controls.lock().unwrap().take().unwrap();
                entered.send(()).unwrap();
                continue_work.await.unwrap();
                "done"
            }),
        );
        let router = ordinary
            .route("/api/health", get(|| async { "healthy" }))
            .route("/api/session/send", post(|body: Bytes| async move { body }));
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let address = listener.local_addr().unwrap();
        let stop = CancellationToken::new();
        let server = tokio::spawn(serve_owned(
            listener,
            router,
            stop.clone(),
            SHUTDOWN_TIMEOUT,
            ConnectionLimits {
                http: 3,
                data: 1,
                ..Default::default()
            },
            || {},
        ));
        let mut work = TcpStream::connect(address).await.unwrap();
        work.write_all(b"GET /work HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(5), active)
            .await
            .unwrap()
            .unwrap();
        for (method, path, data, expected) in [
            ("GET", "/api/health", "", 200),
            (
                "POST",
                "/api/session/send",
                r#"{"content":"ordinary"}"#,
                503,
            ),
            (
                "POST",
                "/api/session/send",
                r#"{"tool_call_id":"ask","content":"yes"}"#,
                200,
            ),
        ] {
            let mut socket = TcpStream::connect(address).await.unwrap();
            let request = format!(
                "{method} {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{data}",
                data.len()
            );
            socket.write_all(request.as_bytes()).await.unwrap();
            let mut response = String::new();
            socket.read_to_string(&mut response).await.unwrap();
            assert!(
                response.starts_with(&format!("HTTP/1.1 {expected}")),
                "{response}"
            );
        }
        release.send(()).unwrap();
        stop.cancel();
        let mut response = String::new();
        work.read_to_string(&mut response).await.unwrap();
        assert!(response.ends_with("done"));
        server.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn shutdown_cuts_an_incomplete_body_before_its_handler_can_commit() {
        use http_body_util::BodyExt;
        let (entered, reading) = oneshot::channel();
        let entered = std::sync::Arc::new(std::sync::Mutex::new(Some(entered)));
        let router = Router::new().route(
            "/work",
            post(move |request: Request| async move {
                let mut body = request.into_body();
                assert_eq!(
                    body.frame()
                        .await
                        .unwrap()
                        .unwrap()
                        .into_data()
                        .unwrap()
                        .as_ref(),
                    b"x"
                );
                entered.lock().unwrap().take().unwrap().send(()).unwrap();
                assert!(body.collect().await.is_err());
                StatusCode::SERVICE_UNAVAILABLE
            }),
        );
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let address = listener.local_addr().unwrap();
        let stop = CancellationToken::new();
        let server = tokio::spawn(serve(listener, router, stop.clone()));
        let mut upload = TcpStream::connect(address).await.unwrap();
        upload
            .write_all(b"POST /work HTTP/1.1\r\nHost: localhost\r\nContent-Length: 2\r\n\r\nx")
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(5), reading)
            .await
            .unwrap()
            .unwrap();
        stop.cancel();
        let mut response = String::new();
        upload.read_to_string(&mut response).await.unwrap();
        assert!(response.starts_with("HTTP/1.1 503"), "{response}");
        server.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn listener_pressure_reclaims_partial_headers_and_keeps_active_work() {
        let (entered, active) = oneshot::channel();
        let (release, proceed) = oneshot::channel();
        let hold = Arc::new(Mutex::new(Some((entered, proceed))));
        let router = Router::new()
            .route("/api/health", get(|| async { "healthy" }))
            .route(
                "/work",
                get(move || async move {
                    let (entered, proceed) = hold.lock().unwrap().take().unwrap();
                    entered.send(()).unwrap();
                    proceed.await.unwrap();
                    "settled"
                }),
            );
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let address = listener.local_addr().unwrap();
        let stop = CancellationToken::new();
        let counts = Arc::new(TransportCounts::default());
        let server = tokio::spawn(serve_owned(
            listener,
            router,
            stop.clone(),
            SHUTDOWN_TIMEOUT,
            ConnectionLimits {
                http: 3,
                counts: counts.clone(),
                ..Default::default()
            },
            || {},
        ));
        let mut work = TcpStream::connect(address).await.unwrap();
        work.write_all(b"GET /work HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(3), active)
            .await
            .unwrap()
            .unwrap();
        let mut partial = TcpStream::connect(address).await.unwrap();
        partial.write_all(b"GET / HTTP/1.1\r\nHost:").await.unwrap();
        let spare = TcpStream::connect(address).await.unwrap();
        let mut control = TcpStream::connect(address).await.unwrap();
        control
            .write_all(b"GET /api/health HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
            .await
            .unwrap();
        let mut response = String::new();
        tokio::time::timeout(
            Duration::from_secs(3),
            control.read_to_string(&mut response),
        )
        .await
        .unwrap()
        .unwrap();
        assert!(response.starts_with("HTTP/1.1 200") && response.ends_with("healthy"));
        let mut ordinary = TcpStream::connect(address).await.unwrap();
        ordinary
            .write_all(b"GET /api/health/ HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
            .await
            .unwrap();
        response.clear();
        tokio::time::timeout(
            Duration::from_secs(3),
            ordinary.read_to_string(&mut response),
        )
        .await
        .unwrap()
        .unwrap();
        assert!(response.starts_with("HTTP/1.1 404"));
        assert_eq!(counts.reclaimed.load(Ordering::Relaxed), 1);
        release.send(()).unwrap();
        response.clear();
        work.read_to_string(&mut response).await.unwrap();
        assert!(response.ends_with("settled"));
        drop(spare);
        stop.cancel();
        server.await.unwrap().unwrap();
        assert_eq!(counts.connections.load(Ordering::Relaxed), 0);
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
