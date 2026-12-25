use std::{
    collections::BTreeMap,
    io,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use axum::{
    body::{Body, HttpBody},
    extract::Request,
    response::Response,
};
use http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode, Uri, Version, header};
use http_body_util::BodyExt;
use tokio::{
    io::AsyncWriteExt,
    net::TcpStream,
    sync::{OwnedSemaphorePermit, Semaphore},
    time::timeout,
};

use super::{FleetHealth, Host, Target, headers, offline, ssh};
use crate::platform::error_response;

const POOL_CONNECTIONS: usize = 100;
const POOL_IDLE: usize = 20;
const KEEP_ALIVE: Duration = Duration::from_secs(5);

struct Wire {
    socket: TcpStream,
    response: headers::ResponseWire,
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
    head: headers::Head,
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
        let mut wire = Wire::connect(port, wait).await?;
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
        idle.retain(|_, (since, wire)| {
            since.elapsed() <= KEEP_ALIVE
                && matches!(wire.socket.try_read(&mut [0]), Err(error) if error.kind() == io::ErrorKind::WouldBlock)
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
    #[error("Fleet client upload ended early: {0}")]
    Upload(axum::Error),
    #[error("Fleet upstream write failed ({write}); reading the response failed: {read}")]
    WriteAndRead { write: io::Error, read: io::Error },
    #[error("Fleet connection closed")]
    Closed,
}

pub(super) async fn dial(port: u16, deadline: Duration) -> io::Result<TcpStream> {
    let socket = timeout(deadline, TcpStream::connect(ssh::address(port))).await??;
    socket.set_nodelay(true)?;
    Ok(socket)
}

impl Wire {
    async fn connect(port: u16, wait: Duration) -> io::Result<Self> {
        Ok(Self {
            socket: dial(port, wait).await?,
            response: headers::ResponseWire::default(),
            slot: None,
        })
    }
}

async fn send(request: Request, mut lease: Lease) -> Result<Exchange, TransferError> {
    let wire = lease.wire.as_mut().expect("leased HTTP connection");
    let (parts, mut body) = request.into_parts();
    let write_error = match upload(&mut wire.socket, &parts, &mut body).await {
        Ok(()) => None,
        Err(TransferError::Io(error)) => {
            tracing::debug!(%error, "Fleet HTTP upstream write failed; checking for a response");
            Some(error)
        }
        Err(error) => return Err(error),
    };
    // HTTPcore tries to read the response even if the socket failed to write the request.
    let response = wire.response.head(&mut wire.socket, &parts.method).await;
    let head = match write_error {
        Some(write) => {
            let mut head = response.map_err(|read| TransferError::WriteAndRead { write, read })?;
            head.keep_alive = false;
            head
        }
        None => response?,
    };
    Ok(Exchange { head, lease })
}

async fn upload(
    socket: &mut TcpStream,
    parts: &http::request::Parts,
    body: &mut Body,
) -> Result<(), TransferError> {
    let target = parts
        .uri
        .path_and_query()
        .map_or("/", http::uri::PathAndQuery::as_str);
    let mut head = format!("{} {target} HTTP/1.1\r\n", parts.method).into_bytes();
    for (name, value) in &parts.headers {
        head.extend_from_slice(name.as_str().as_bytes());
        head.extend_from_slice(b": ");
        head.extend_from_slice(value.as_bytes());
        head.extend_from_slice(b"\r\n");
    }
    let chunked = parts.headers.contains_key(header::TRANSFER_ENCODING);
    if !chunked
        && !parts.headers.contains_key(header::CONTENT_LENGTH)
        && let Some(length) = body.size_hint().exact()
        && length != 0
    {
        head.extend_from_slice(format!("content-length: {length}\r\n").as_bytes());
    }
    head.extend_from_slice(b"\r\n");
    socket.write_all(&head).await?;
    while let Some(frame) = body.frame().await {
        let frame = frame.map_err(TransferError::Upload)?;
        if let Ok(data) = frame.into_data()
            && !data.is_empty()
        {
            if chunked {
                socket
                    .write_all(format!("{:x}\r\n", data.len()).as_bytes())
                    .await?;
            }
            socket.write_all(&data).await?;
            if chunked {
                socket.write_all(b"\r\n").await?;
            }
        }
    }
    if chunked {
        socket.write_all(b"0\r\n\r\n").await?;
    }
    socket.flush().await?;
    Ok(())
}

impl Exchange {
    async fn next_data(&mut self) -> io::Result<Option<axum::body::Bytes>> {
        let wire = self.lease.wire.as_mut().expect("reading HTTP connection");
        wire.response.data(&mut wire.socket).await
    }

    fn is_complete(&self) -> bool {
        self.lease
            .wire
            .as_ref()
            .is_none_or(|wire| wire.response.is_complete())
    }

    fn finish(&mut self, target: &Target) {
        if let Some(wire) = self.lease.wire.take()
            && self.head.keep_alive
            && !wire.response.buffered()
        {
            target.http.recycle(wire);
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
            wire: Some(Wire::connect(port, wait).await?),
            _permit: None,
        };
        let mut exchange = send(request, lease).await?;
        let status = exchange.head.status;
        anyhow::ensure!(
            status.is_success(),
            "Remote Gateway health returned HTTP {status}"
        );
        let mut bytes = Vec::new();
        while let Some(chunk) = exchange.next_data().await? {
            bytes.extend_from_slice(&chunk);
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
            let status = exchange.head.status;
            if exchange.is_complete()
                && !(status.is_informational() || connect && status.is_success())
            {
                exchange.finish(&target);
            }
            Ok(exchange)
        } => result,
    };
    match result {
        Ok(exchange) if exchange.head.status == StatusCode::SWITCHING_PROTOCOLS => {
            drop(exchange);
            host.lost(&target);
            offline(alias)
        }
        Ok(exchange) if connect && exchange.head.status.is_success() => error_response(
            StatusCode::BAD_GATEWAY,
            None,
            Some("Unexpected Fleet upstream upgrade"),
        ),
        Ok(mut exchange) => {
            let mut response = Response::new(Body::empty());
            *response.status_mut() = exchange.head.status;
            *response.headers_mut() = std::mem::take(&mut exchange.head.headers);
            downstream_headers(response.headers_mut(), alias, target.port);
            if !exchange.is_complete() {
                *response.body_mut() = body_stream(exchange, host, target);
            }
            response
        }
        Err(TransferError::Upload(error)) => {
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
            let data = tokio::select! {
                biased;
                () = target.stop.cancelled() => Err(TransferError::Closed),
                result = exchange.next_data() => result.map_err(TransferError::Io),
            };
            match data {
                Ok(Some(data)) => {
                    let done = exchange.is_complete();
                    if done { exchange.finish(&target); }
                    yield Ok(data);
                    if done { break; }
                }
                Ok(None) => {
                    exchange.finish(&target);
                    break;
                }
                Err(error) => {
                    if !matches!(error, TransferError::Closed) {
                        tracing::debug!(alias = %host.spec.alias, %error, "Fleet HTTP response interrupted");
                        host.lost(&target);
                    }
                    yield Err(error);
                    break;
                }
            }
        }
    };
    Body::from_stream(stream)
}
