use std::{
    collections::BTreeMap,
    io,
    pin::Pin,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU8, AtomicU64, AtomicUsize, Ordering},
    },
    task::Context,
    time::{Duration, Instant},
};

use axum::{
    body::{Body, HttpBody},
    extract::Request,
    response::Response,
};
use http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode, Uri, Version, header};
use http_body_util::BodyExt;
use hyper::{body::Incoming, client::conn::http1};
use hyper_util::rt::TokioIo;
use tokio::{
    net::TcpStream,
    sync::{OwnedSemaphorePermit, Semaphore},
    time::timeout,
};

use super::{FleetHealth, Host, Target, headers, offline, ssh};
use crate::platform::error_response;

const POOL_CONNECTIONS: usize = 100;
const POOL_IDLE: usize = 20;
const KEEP_ALIVE: Duration = Duration::from_secs(5);

type Driver = http1::Connection<TokioIo<headers::TunnelStream>, Body>;

struct Wire {
    sender: http1::SendRequest<Body>,
    driver: Driver,
    next_response: Arc<AtomicU8>,
    upload: Arc<headers::UploadOrder>,
    slot: Option<ConnectionSlot>,
}

struct ConnectionSlot {
    id: u64,
    count: Arc<AtomicUsize>,
}

impl Drop for ConnectionSlot {
    fn drop(&mut self) {
        self.count.fetch_sub(1, Ordering::Relaxed);
    }
}

struct Lease {
    wire: Option<Wire>,
    _permit: Option<OwnedSemaphorePermit>,
}

struct Exchange {
    response: http::Response<Incoming>,
    lease: Lease,
}

pub(super) struct ProxyClient {
    active: Arc<Semaphore>,
    idle: Mutex<BTreeMap<u64, (Instant, Wire)>>,
    open: Arc<AtomicUsize>,
    next_id: AtomicU64,
}

impl ProxyClient {
    pub fn new() -> Self {
        Self {
            active: Arc::new(Semaphore::new(POOL_CONNECTIONS)),
            idle: Mutex::new(BTreeMap::new()),
            open: Arc::default(),
            next_id: AtomicU64::new(0),
        }
    }

    pub fn close(&self) {
        self.active.close();
        self.idle.lock().unwrap().clear();
    }

    async fn checkout(&self, port: u16, wait: Duration) -> Result<Lease, TransferError> {
        let permit = self
            .active
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| TransferError::Closed)?;
        let mut lease = Lease {
            wire: None,
            _permit: Some(permit),
        };
        let cached = {
            let mut idle = self.idle.lock().unwrap();
            self.evict_idle(&mut idle);
            idle.pop_first().map(|(_, (_, wire))| wire)
        };
        if let Some(wire) = cached {
            lease.wire = Some(wire);
            return Ok(lease);
        }
        self.open.fetch_add(1, Ordering::Relaxed);
        let slot = ConnectionSlot {
            id: self.next_id.fetch_add(1, Ordering::Relaxed),
            count: self.open.clone(),
        };
        let mut wire = connect(port, wait).await?;
        wire.slot = Some(slot);
        lease.wire = Some(wire);
        Ok(lease)
    }

    fn recycle(&self, wire: Wire) {
        let mut idle = self.idle.lock().unwrap();
        if self.active.is_closed() {
            return;
        }
        let id = wire.slot.as_ref().expect("pooled connection").id;
        idle.insert(id, (Instant::now(), wire));
        self.evict_idle(&mut idle);
    }

    fn evict_idle(&self, idle: &mut BTreeMap<u64, (Instant, Wire)>) {
        let mut context = Context::from_waker(futures_util::task::noop_waker_ref());
        idle.retain(|_, (since, wire)| {
            since.elapsed() <= KEEP_ALIVE
                && Pin::new(&mut wire.driver).poll(&mut context).is_pending()
        });
        // Locked HTTPcore measures surplus against all entries when iterating idle sockets.
        while self.open.load(Ordering::Relaxed) > POOL_IDLE && idle.pop_first().is_some() {}
    }
}

pub(super) fn strip_hop_headers(headers: &mut HeaderMap) {
    let named = headers
        .get_all(header::CONNECTION)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .filter_map(|name| HeaderName::from_bytes(name.trim().as_bytes()).ok())
        .collect::<Vec<_>>();
    for name in named {
        headers.remove(name);
    }
    for name in [
        "connection",
        "keep-alive",
        "proxy-authenticate",
        "proxy-authorization",
        "proxy-connection",
        "te",
        "trailer",
        "transfer-encoding",
        "upgrade",
    ] {
        headers.remove(name);
    }
}

pub(super) fn upstream_headers(
    mut headers: HeaderMap,
    authorization: Option<&HeaderValue>,
) -> HeaderMap {
    strip_hop_headers(&mut headers);
    if let Some(key) = authorization {
        headers.remove("x-api-key");
        headers.insert(header::AUTHORIZATION, key.clone());
    }
    headers
}

fn rewrite_location(value: &HeaderValue, alias: &str, port: u16) -> Option<HeaderValue> {
    let raw = value.as_bytes();
    let suffix = if raw.starts_with(b"/") && !raw.starts_with(b"//") {
        raw
    } else {
        let rest = raw
            .get(7..)
            .filter(|_| raw[..7].eq_ignore_ascii_case(b"http://"))?;
        let end = rest
            .iter()
            .position(|byte| b"/?#".contains(byte))
            .unwrap_or(rest.len());
        let authority: http::uri::Authority =
            std::str::from_utf8(&rest[..end]).ok()?.parse().ok()?;
        if authority.host() != "127.0.0.1"
            || authority
                .as_str()
                .split_once(':')
                .map_or(Some(80), |(_, port)| port.parse().ok())
                != Some(port)
        {
            return None;
        }
        &rest[end..]
    };
    let mut location = format!("/m/{alias}").into_bytes();
    if !suffix.starts_with(b"/") {
        location.push(b'/');
    }
    location.extend_from_slice(suffix);
    HeaderValue::from_bytes(&location).ok()
}

fn downstream_headers(headers: &mut HeaderMap, alias: &str, port: u16) {
    strip_hop_headers(headers);
    let locations = headers
        .get_all(header::LOCATION)
        .iter()
        .map(|value| rewrite_location(value, alias, port).unwrap_or_else(|| value.clone()))
        .collect::<Vec<_>>();
    headers.remove(header::LOCATION);
    for value in locations {
        headers.append(header::LOCATION, value);
    }
}

#[derive(Debug, thiserror::Error)]
enum TransferError {
    #[error(transparent)]
    Io(#[from] io::Error),
    #[error(transparent)]
    Http(#[from] hyper::Error),
    #[error("Fleet connection closed")]
    Closed,
}

pub(super) async fn dial(port: u16, deadline: Duration) -> io::Result<TcpStream> {
    let socket = timeout(deadline, TcpStream::connect(ssh::address(port))).await??;
    socket.set_nodelay(true)?;
    Ok(socket)
}

async fn connect(port: u16, wait: Duration) -> Result<Wire, TransferError> {
    let socket = dial(port, wait).await?;
    let (socket, next_response) = headers::TunnelStream::new(socket);
    let upload = socket.upload.clone();
    let (sender, driver) = http1::Builder::new()
        .max_headers(headers::HTTP_HEADER_MAP_ENTRIES)
        .read_buf_exact_size(Some(headers::HTTP_READ_BYTES))
        .handshake(TokioIo::new(socket))
        .await?;
    Ok(Wire {
        sender,
        driver,
        next_response,
        upload,
        slot: None,
    })
}

struct UploadBody {
    body: Body,
    upload: Arc<headers::UploadOrder>,
}

impl HttpBody for UploadBody {
    type Data = axum::body::Bytes;
    type Error = axum::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Result<hyper::body::Frame<Self::Data>, Self::Error>>> {
        let frame = std::task::ready!(Pin::new(&mut self.body).poll_frame(cx));
        if self.body.is_end_stream()
            || frame
                .as_ref()
                .is_none_or(|result| result.as_ref().is_ok_and(hyper::body::Frame::is_trailers))
        {
            self.upload.end_body();
        }
        std::task::Poll::Ready(frame)
    }

    fn size_hint(&self) -> hyper::body::SizeHint {
        self.body.size_hint()
    }
    fn is_end_stream(&self) -> bool {
        self.body.is_end_stream()
    }
}

async fn send(request: Request, mut lease: Lease) -> Result<Exchange, TransferError> {
    let wire = lease.wire.as_mut().expect("leased HTTP connection");
    let method = match *request.method() {
        Method::HEAD => headers::RequestMethod::Head,
        Method::CONNECT => headers::RequestMethod::Connect,
        _ => headers::RequestMethod::Other,
    };
    wire.next_response.store(method as u8, Ordering::Relaxed);
    let request = request.map(|body| {
        if body.is_end_stream() {
            body
        } else {
            wire.upload.begin();
            Body::new(UploadBody {
                body,
                upload: wire.upload.clone(),
            })
        }
    });
    let mut sent = std::pin::pin!(wire.sender.send_request(request));
    let response = tokio::select! {
        biased;
        response = &mut sent => response?,
        done = &mut wire.driver => {
            lease.wire = None;
            done?;
            sent.await?
        }
    };
    Ok(Exchange { response, lease })
}

impl Exchange {
    async fn next_frame(
        &mut self,
    ) -> Result<Option<hyper::body::Frame<axum::body::Bytes>>, hyper::Error> {
        loop {
            let body = self.response.body_mut();
            let Some(wire) = self.lease.wire.as_mut() else {
                return body.frame().await.transpose();
            };
            tokio::select! {
                biased;
                frame = body.frame() => return frame.transpose(),
                result = &mut wire.driver => {
                    self.lease.wire = None;
                    result?;
                }
            }
        }
    }

    async fn finish(&mut self, target: &Target) -> Result<(), TransferError> {
        let Some(mut wire) = self.lease.wire.take() else {
            return Ok(());
        };
        // Readiness requires the response and the upload to finish their HTTP/1 cycle.
        tokio::select! {
            biased;
            () = target.stop.cancelled() => Err(TransferError::Closed),
            done = &mut wire.driver => done.map_err(TransferError::from),
            ready = wire.sender.ready() => {
                if ready.is_ok() {
                    target.http.recycle(wire);
                }
                Ok(())
            }
        }
    }
}

pub(super) async fn health(port: u16, wait: Duration) -> anyhow::Result<FleetHealth> {
    timeout(wait, async {
        #[derive(serde::Deserialize)]
        struct HealthReport {
            service: String,
            status: String,
            #[serde(flatten)]
            health: FleetHealth,
        }
        let request = Request::builder()
            .uri("/api/health")
            .header(header::HOST, ssh::address(port).to_string())
            .body(Body::empty())?;
        let lease = Lease {
            wire: Some(connect(port, wait).await?),
            _permit: None,
        };
        let mut exchange = send(request, lease).await?;
        let status = exchange.response.status();
        anyhow::ensure!(
            status.is_success(),
            "Remote Gateway health returned HTTP {status}"
        );
        let mut bytes = Vec::new();
        while let Some(frame) = exchange.next_frame().await? {
            if let Ok(chunk) = frame.into_data() {
                bytes.extend_from_slice(&chunk);
            }
        }
        let report: HealthReport = serde_json::from_slice(&bytes)
            .map_err(|_| anyhow::anyhow!("Invalid remote Gateway health response"))?;
        anyhow::ensure!(
            report.service == "wing-gateway" && report.status == "ok",
            "SSH forwarded port did not report Gateway health"
        );
        Ok(report.health)
    })
    .await
    .map_err(|_| anyhow::anyhow!("Timed out checking remote Gateway health"))?
}

fn request_for_remote(request: Request, raw: Uri, target: &Target) -> Request {
    let (mut parts, body) = request.into_parts();
    parts.version = Version::HTTP_11;
    parts.uri = raw;
    parts.headers = upstream_headers(parts.headers, target.authorization.as_ref());
    parts.headers.remove("x-forwarded-proto");
    parts.headers.insert(
        header::HOST,
        HeaderValue::from_str(&ssh::address(target.port).to_string()).unwrap(),
    );
    parts.extensions.clear();
    let body = if body.size_hint().exact().is_none() && !body.is_end_stream() {
        parts.headers.remove(header::CONTENT_LENGTH);
        parts.headers.insert(
            header::TRANSFER_ENCODING,
            HeaderValue::from_static("chunked"),
        );
        Body::from_stream(body.into_data_stream())
    } else {
        body
    };
    Request::from_parts(parts, body)
}

pub(super) async fn proxy(
    request: Request,
    raw: Uri,
    host: Arc<Host>,
    target: Arc<Target>,
) -> Response {
    let alias = &host.spec.alias;
    let connect = request.method() == Method::CONNECT;
    let request = request_for_remote(request, raw, &target);
    let result = tokio::select! {
        biased;
        () = target.stop.cancelled() => Err(TransferError::Closed),
        result = async {
            let lease = target.http.checkout(target.port, target.timeout).await?;
            let mut exchange = send(request, lease).await?;
            let status = exchange.response.status();
            if exchange.response.body().is_end_stream()
                && !(status.is_informational() || connect && status.is_success())
            {
                exchange.finish(&target).await?;
            }
            Ok(exchange)
        } => result,
    };
    match result {
        Ok(exchange)
            if exchange.response.status().is_informational()
                || (connect && exchange.response.status().is_success()) =>
        {
            error_response(
                StatusCode::BAD_GATEWAY,
                None,
                Some("Unexpected Fleet upstream upgrade"),
            )
        }
        Ok(mut exchange) => {
            let mut response = Response::new(Body::empty());
            *response.status_mut() = exchange.response.status();
            *response.headers_mut() = std::mem::take(exchange.response.headers_mut());
            downstream_headers(response.headers_mut(), alias, target.port);
            if !exchange.response.body().is_end_stream() {
                *response.body_mut() = body_stream(exchange, host, target);
            }
            response
        }
        Err(TransferError::Http(error)) if error.is_user() => {
            tracing::debug!(%error, "Fleet client upload ended early");
            error_response(StatusCode::from_u16(499).unwrap(), None, None)
        }
        Err(TransferError::Closed) => offline(alias),
        Err(error) => {
            tracing::debug!(%alias, %error, "Fleet HTTP upstream failed");
            host.lost(&target);
            offline(alias)
        }
    }
}

fn body_stream(mut exchange: Exchange, host: Arc<Host>, target: Arc<Target>) -> Body {
    let stream = async_stream::stream! {
        loop {
            let frame: Result<_, TransferError> = tokio::select! {
                biased;
                () = target.stop.cancelled() => Err(TransferError::Closed),
                result = exchange.next_frame() => result.map_err(TransferError::Http),
            };
            let result = match frame {
                Ok(Some(frame)) => {
                    if exchange.response.body().is_end_stream() {
                        let result = exchange.finish(&target).await;
                        if let Ok(data) = frame.into_data() { yield Ok(data); }
                        result
                    } else {
                        if let Ok(data) = frame.into_data() { yield Ok(data); }
                        continue;
                    }
                }
                Ok(None) => exchange.finish(&target).await,
                Err(error) => Err(error),
            };
            if let Err(error) = result {
                if !matches!(error, TransferError::Closed) {
                    tracing::debug!(alias = %host.spec.alias, %error, "Fleet HTTP response interrupted");
                    host.lost(&target);
                }
                yield Err(error);
            }
            break;
        }
    };
    Body::from_stream(stream)
}
