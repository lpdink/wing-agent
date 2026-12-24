use std::{error::Error as _, io, sync::Arc, time::Duration};

use axum::{
    body::{Body, HttpBody},
    extract::Request,
    response::Response,
};
use http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode, Uri, Version, header};
use http_body_util::BodyExt;
use hyper::{body::Incoming, client::conn::http1};
use hyper_util::{
    client::legacy::{Client, connect::HttpConnector},
    rt::{TokioExecutor, TokioIo, TokioTimer},
};
use tokio::{
    net::TcpStream,
    sync::{OwnedSemaphorePermit, Semaphore},
    time::timeout,
};

use super::{FleetHealth, Host, Target, offline, ssh};
use crate::platform::error_response;

pub(super) struct ProxyClient {
    client: Client<HttpConnector, Body>,
    active: Arc<Semaphore>,
}

impl ProxyClient {
    pub fn new(connect_timeout: Duration) -> Self {
        let mut connector = HttpConnector::new();
        connector.set_connect_timeout(Some(connect_timeout));
        connector.set_nodelay(true);
        Self {
            client: Client::builder(TokioExecutor::new())
                .pool_timer(TokioTimer::new())
                .pool_idle_timeout(Duration::from_secs(5))
                .pool_max_idle_per_host(20)
                .build(connector),
            active: Arc::new(Semaphore::new(100)),
        }
    }
}

type Driver = http1::Connection<TokioIo<TcpStream>, Body>;

struct Exchange {
    response: http::Response<Incoming>,
    driver: Option<Driver>,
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
    #[error(transparent)]
    Proxy(#[from] hyper_util::client::legacy::Error),
    #[error("Fleet connection closed")]
    Closed,
}

pub(super) async fn dial(port: u16, deadline: Duration) -> io::Result<TcpStream> {
    let socket = timeout(deadline, TcpStream::connect(ssh::address(port))).await??;
    socket.set_nodelay(true)?;
    Ok(socket)
}

async fn send(request: Request, port: u16, deadline: Duration) -> Result<Exchange, TransferError> {
    let socket = dial(port, deadline).await?;
    let (mut sender, mut driver) = http1::handshake(TokioIo::new(socket)).await?;
    let mut sent = std::pin::pin!(sender.send_request(request));
    let exchange = tokio::select! {
        biased;
        response = &mut sent => Exchange { response: response?, driver: Some(driver) },
        done = &mut driver => {
            done?;
            Exchange { response: sent.await?, driver: None }
        }
    };
    Ok(exchange)
}

async fn next_frame(
    exchange: &mut Exchange,
) -> Result<Option<hyper::body::Frame<axum::body::Bytes>>, hyper::Error> {
    loop {
        let body = exchange.response.body_mut();
        let Some(driver) = exchange.driver.as_mut() else {
            return body.frame().await.transpose();
        };
        tokio::select! {
            biased;
            frame = body.frame() => return frame.transpose(),
            result = driver => {
                exchange.driver = None;
                result?;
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
        let mut exchange = send(request, port, wait).await?;
        let status = exchange.response.status();
        anyhow::ensure!(
            status.is_success(),
            "Remote Gateway health returned HTTP {status}"
        );
        let mut bytes = Vec::new();
        while let Some(frame) = next_frame(&mut exchange).await? {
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
    parts.uri = Uri::builder()
        .scheme("http")
        .authority(ssh::address(target.port).to_string())
        .path_and_query(
            raw.path_and_query()
                .expect("origin-form Fleet request")
                .clone(),
        )
        .build()
        .expect("loopback Fleet URI");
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
            let permit = target.http.active.clone().acquire_owned().await
                .map_err(|_| TransferError::Closed)?;
            let response = target.http.client.request(request).await?;
            Ok((response, permit))
        } => result,
    };
    match result {
        Ok((upstream, _))
            if upstream.status().is_informational()
                || (connect && upstream.status().is_success()) =>
        {
            error_response(
                StatusCode::BAD_GATEWAY,
                None,
                Some("Unexpected Fleet upstream upgrade"),
            )
        }
        Ok((mut upstream, permit)) => {
            let mut response = Response::new(Body::empty());
            *response.status_mut() = upstream.status();
            *response.headers_mut() = std::mem::take(upstream.headers_mut());
            downstream_headers(response.headers_mut(), alias, target.port);
            if !upstream.body().is_end_stream() {
                *response.body_mut() = body_stream(upstream.into_body(), host, target, permit);
            }
            response
        }
        Err(TransferError::Proxy(error))
            if error
                .source()
                .and_then(|source| source.downcast_ref::<hyper::Error>())
                .is_some_and(hyper::Error::is_user) =>
        {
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

fn body_stream(
    mut body: Incoming,
    host: Arc<Host>,
    target: Arc<Target>,
    permit: OwnedSemaphorePermit,
) -> Body {
    let stream = async_stream::stream! {
        let _permit = permit;
        loop {
            let frame: anyhow::Result<_> = tokio::select! {
                biased;
                () = target.stop.cancelled() => Err(TransferError::Closed.into()),
                result = body.frame() => result.transpose().map_err(|error| {
                    tracing::debug!(alias = %host.spec.alias, %error, "Fleet HTTP response interrupted");
                    host.lost(&target);
                    error.into()
                }),
            };
            match frame {
                Ok(Some(frame)) => {
                    if let Ok(data) = frame.into_data() { yield Ok(data); }
                }
                Ok(None) => break,
                Err(error) => { yield Err(error); break; }
            }
        }
    };
    Body::from_stream(stream)
}
