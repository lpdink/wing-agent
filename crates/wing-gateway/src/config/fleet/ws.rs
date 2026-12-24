use std::{collections::HashSet, sync::Arc, time::Duration};

use axum::{body::Body, extract::Request, response::Response};
use base64::{Engine, engine::general_purpose::STANDARD};
use futures_util::{Sink, SinkExt, Stream, StreamExt};
use http::{HeaderMap, HeaderValue, Method, StatusCode, Uri, Version, header, uri::Authority};
use http_body_util::BodyExt;
use hyper::{
    client::conn::http1,
    upgrade::{OnUpgrade, Upgraded},
};
use hyper_util::rt::TokioIo;
use tokio::{
    io::{AsyncRead, AsyncWrite},
    time::timeout,
};
use tokio_tungstenite::{
    WebSocketStream,
    tungstenite::{
        self, Message,
        error::CapacityError,
        handshake::{client::generate_key, derive_accept_key},
        protocol::{CloseFrame, Role, WebSocketConfig, frame::coding::CloseCode},
    },
};
use tokio_util::sync::CancellationToken;

use crate::platform::error_response;

use super::{Fleet, Host, Target, headers, http as transport, offline};

const CLOSE_WAIT: Duration = Duration::from_secs(1);
const MAX_MESSAGE: usize = 16 * 1024 * 1024;
const WS_REJECTION_BYTES: usize = 1024 * 1024;

pub(super) fn requested(headers: &HeaderMap) -> bool {
    tokens(headers, header::UPGRADE).any(|value| value.eq_ignore_ascii_case("websocket"))
}

fn tokens(headers: &HeaderMap, name: http::HeaderName) -> impl Iterator<Item = &str> {
    headers
        .get_all(name)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(',').map(str::trim))
}

fn single(headers: &HeaderMap, name: http::HeaderName) -> Option<&HeaderValue> {
    let mut values = headers.get_all(name).iter();
    let value = values.next()?;
    values.next().is_none().then_some(value)
}

fn protocols(headers: &HeaderMap) -> Option<Vec<&str>> {
    let mut seen = HashSet::new();
    let mut ordered = Vec::new();
    for line in headers.get_all(header::SEC_WEBSOCKET_PROTOCOL) {
        for token in line.to_str().ok()?.split(',').map(str::trim) {
            if http::HeaderName::from_bytes(token.as_bytes()).is_err() || !seen.insert(token) {
                return None;
            }
            ordered.push(token);
        }
    }
    Some(ordered)
}

fn configuration(max_message_size: Option<usize>) -> WebSocketConfig {
    WebSocketConfig::default()
        .read_buffer_size(16 * 1024)
        .write_buffer_size(0)
        .max_message_size(max_message_size)
        .max_frame_size(max_message_size)
}

fn client_key(request: &Request) -> Option<&HeaderValue> {
    let headers = request.headers();
    let key = single(headers, header::SEC_WEBSOCKET_KEY)?;
    if request.method() != Method::GET
        || request.version() != Version::HTTP_11
        || !headers
            .get(header::UPGRADE)?
            .as_bytes()
            .eq_ignore_ascii_case(b"websocket")
        || !tokens(headers, header::CONNECTION).any(|value| value.eq_ignore_ascii_case("upgrade"))
        || single(headers, header::SEC_WEBSOCKET_VERSION)?.as_bytes() != b"13"
        || STANDARD.decode(key.as_bytes()).ok()?.len() != 16
        || request.extensions().get::<OnUpgrade>().is_none()
    {
        return None;
    }
    Some(key)
}

fn upstream_request(headers: &HeaderMap, raw: Uri, target: &Target) -> Option<Request> {
    let authority = match headers.get(header::HOST) {
        Some(_) => single(headers, header::HOST)?
            .to_str()
            .ok()?
            .parse::<Authority>()
            .ok()?,
        None => Authority::from_static("127.0.0.1"),
    };
    if authority.as_str().contains('@') {
        return None;
    }
    let mut request = Request::builder().uri(raw).body(Body::empty()).ok()?;
    let protocols = protocols(headers)?.join(", ");
    let mut headers = transport::upstream_headers(headers.clone(), target.authorization.as_ref());
    for name in [
        header::SEC_WEBSOCKET_KEY,
        header::SEC_WEBSOCKET_VERSION,
        header::SEC_WEBSOCKET_EXTENSIONS,
        header::SEC_WEBSOCKET_PROTOCOL,
        header::SEC_WEBSOCKET_ACCEPT,
        header::CONTENT_LENGTH,
    ] {
        headers.remove(name);
    }
    headers.insert(
        header::HOST,
        HeaderValue::from_str(authority.as_str()).ok()?,
    );
    headers.insert(header::CONNECTION, HeaderValue::from_static("Upgrade"));
    headers.insert(header::UPGRADE, HeaderValue::from_static("websocket"));
    headers.insert(
        header::SEC_WEBSOCKET_KEY,
        HeaderValue::from_str(&generate_key()).ok()?,
    );
    headers.insert(
        header::SEC_WEBSOCKET_VERSION,
        HeaderValue::from_static("13"),
    );
    if !protocols.is_empty() {
        headers.insert(
            header::SEC_WEBSOCKET_PROTOCOL,
            HeaderValue::from_str(&protocols).ok()?,
        );
    }
    *request.headers_mut() = headers;
    Some(request)
}

pub(super) async fn proxy(
    mut request: Request,
    raw: Uri,
    fleet: Arc<Fleet>,
    host: Arc<Host>,
    target: Arc<Target>,
) -> Response {
    let alias = &host.spec.alias;
    let bad_request = || {
        error_response(
            StatusCode::BAD_REQUEST,
            None,
            Some("Invalid WebSocket request"),
        )
    };
    let Some(key) = client_key(&request) else {
        return bad_request();
    };
    let accept = derive_accept_key(key.as_bytes());
    let Some(upstream_request) = upstream_request(request.headers(), raw, &target) else {
        return bad_request();
    };
    let upstream = tokio::select! {
        biased;
        () = target.stop.cancelled() => return offline(alias),
        result = timeout(target.timeout, open(upstream_request, &target)) => result,
    };
    let (remote, protocol) = match upstream {
        Ok(Ok(Join::Upgraded(remote, protocol))) => (remote, protocol),
        Ok(Ok(Join::Rejected(status))) => {
            return error_response(status, Some("fleet_upstream_rejected"), None);
        }
        Ok(Err(error)) => {
            tracing::debug!(%alias, %error, "Fleet WebSocket upstream handshake failed");
            host.lost(&target);
            return offline(alias);
        }
        Err(_) => {
            tracing::debug!(%alias, "Fleet WebSocket upstream handshake timed out");
            host.lost(&target);
            return offline(alias);
        }
    };
    let mut response = Response::new(Body::empty());
    *response.status_mut() = StatusCode::SWITCHING_PROTOCOLS;
    let headers = response.headers_mut();
    headers.insert(header::CONNECTION, HeaderValue::from_static("upgrade"));
    headers.insert(header::UPGRADE, HeaderValue::from_static("websocket"));
    headers.insert(
        header::SEC_WEBSOCKET_ACCEPT,
        HeaderValue::from_str(&accept).unwrap(),
    );
    if let Some(protocol) = protocol {
        headers.insert(header::SEC_WEBSOCKET_PROTOCOL, protocol);
    }
    let upgrade = hyper::upgrade::on(&mut request);
    let stop = fleet.stop().clone();
    if let Err(error) = fleet.upgrade(async move {
        let upgraded = tokio::select! {
            biased;
            () = target.stop.cancelled() => return,
            result = timeout(target.timeout, upgrade) => result,
        };
        match upgraded {
            Ok(Ok(socket)) => {
                let local = WebSocketStream::from_raw_socket(
                    TokioIo::new(socket),
                    Role::Server,
                    Some(configuration(Some(MAX_MESSAGE))),
                )
                .await;
                let remote = WebSocketStream::from_raw_socket(
                    TokioIo::new(remote),
                    Role::Client,
                    Some(configuration(None)),
                )
                .await;
                bridge(local, remote, &stop, &target.stop).await;
            }
            Ok(Err(error)) => tracing::debug!(%error, "Fleet downstream upgrade cancelled"),
            Err(_) => tracing::debug!("Fleet downstream upgrade timed out"),
        }
    }) {
        return crate::platform::gateway_error(error);
    }
    response
}

enum Join {
    Upgraded(Upgraded, Option<HeaderValue>),
    Rejected(StatusCode),
}

async fn open(request: Request, target: &Target) -> anyhow::Result<Join> {
    let expect = derive_accept_key(request.headers()[header::SEC_WEBSOCKET_KEY].as_bytes());
    let offered = tokens(request.headers(), header::SEC_WEBSOCKET_PROTOCOL)
        .map(str::to_owned)
        .collect::<Vec<_>>();
    let socket = transport::dial(target.port, target.timeout).await?;
    let (socket, _) = headers::TunnelStream::new(socket, headers::Rules::WebSocket);
    let (mut sender, driver) = http1::Builder::new()
        .max_headers(headers::WS_HEADER_COUNT)
        .max_buf_size(headers::WS_HEADER_BYTES)
        .handshake(TokioIo::new(socket))
        .await?;
    let mut driver = std::pin::pin!(driver.with_upgrades());
    let mut handshake = std::pin::pin!(async {
        let mut response = sender.send_request(request).await?;
        if response.status() != StatusCode::SWITCHING_PROTOCOLS {
            let mut bytes = 0;
            while let Some(frame) = response.body_mut().frame().await {
                if let Ok(chunk) = frame?.into_data() {
                    bytes += chunk.len();
                    anyhow::ensure!(
                        bytes <= WS_REJECTION_BYTES,
                        "Fleet WebSocket rejection body exceeds 1 MiB"
                    );
                }
            }
            return Ok(Join::Rejected(response.status()));
        }
        let headers = response.headers();
        anyhow::ensure!(
            requested(headers)
                && tokens(headers, header::CONNECTION)
                    .any(|token| token.eq_ignore_ascii_case("upgrade"))
                && single(headers, header::SEC_WEBSOCKET_ACCEPT)
                    .is_some_and(|value| value.as_bytes() == expect.as_bytes())
                && !headers.contains_key(header::SEC_WEBSOCKET_EXTENSIONS),
            "Invalid WebSocket response from Fleet upstream"
        );
        let protocol = headers.get(header::SEC_WEBSOCKET_PROTOCOL).cloned();
        if let Some(protocol) = &protocol {
            anyhow::ensure!(
                headers
                    .get_all(header::SEC_WEBSOCKET_PROTOCOL)
                    .iter()
                    .count()
                    == 1
                    && offered
                        .iter()
                        .any(|name| name.as_bytes() == protocol.as_bytes()),
                "Fleet upstream selected an unoffered WebSocket subprotocol"
            );
        }
        Ok(Join::Upgraded(
            hyper::upgrade::on(&mut response).await?,
            protocol,
        ))
    });
    tokio::select! {
        biased;
        result = &mut handshake => result,
        done = &mut driver => { done?; handshake.await }
    }
}

enum End {
    Close(Option<CloseFrame>),
    Lost,
    WriteFailed,
    TooLarge,
}

async fn relay(
    mut from: impl Stream<Item = tungstenite::Result<Message>> + Unpin,
    mut to: impl Sink<Message, Error = tungstenite::Error> + Unpin,
) -> End {
    while let Some(frame) = from.next().await {
        match frame {
            Ok(message @ (Message::Text(_) | Message::Binary(_))) => {
                if let Err(error) = to.send(message).await {
                    tracing::debug!(%error, "Fleet WebSocket write failed");
                    return End::WriteFailed;
                }
            }
            Ok(Message::Close(frame)) => return End::Close(frame),
            Ok(_) => (),
            Err(tungstenite::Error::Capacity(CapacityError::MessageTooLong { .. })) => {
                return End::TooLarge;
            }
            Err(error) => {
                tracing::debug!(%error, "Fleet WebSocket stream ended");
                break;
            }
        }
    }
    End::Lost
}

fn close(code: CloseCode, reason: &'static str) -> Message {
    Message::Close(Some(CloseFrame {
        code,
        reason: reason.into(),
    }))
}

async fn close_peer<S: AsyncRead + AsyncWrite + Unpin>(
    socket: &mut WebSocketStream<S>,
    message: Message,
) {
    if socket.send(message).await.is_ok() {
        while let Some(Ok(message)) = socket.next().await {
            if message.is_close() {
                break;
            }
        }
    }
}

fn forwarded_close(frame: Option<CloseFrame>) -> Message {
    frame.map_or_else(
        || close(CloseCode::Normal, ""),
        |frame| Message::Close(Some(frame)),
    )
}

async fn bridge<L, R>(
    mut local: WebSocketStream<L>,
    mut remote: WebSocketStream<R>,
    stop: &CancellationToken,
    lost: &CancellationToken,
) where
    L: AsyncRead + AsyncWrite + Unpin,
    R: AsyncRead + AsyncWrite + Unpin,
{
    enum Side {
        Local(End),
        Remote(End),
        ShuttingDown,
        TunnelLost,
    }
    let end = {
        let (local_write, local_read) = (&mut local).split();
        let (remote_write, remote_read) = (&mut remote).split();
        let mut to_local = std::pin::pin!(relay(remote_read, local_write));
        let mut to_remote = std::pin::pin!(relay(local_read, remote_write));
        let first = tokio::select! {
            biased;
            () = stop.cancelled() => Side::ShuttingDown,
            () = lost.cancelled() => Side::TunnelLost,
            end = &mut to_local => Side::Remote(end),
            end = &mut to_remote => Side::Local(end),
        };
        if matches!(first, Side::Local(End::WriteFailed)) {
            // The remote sender can fail after the reader has already received a Close.
            tokio::select! {
                biased;
                () = stop.cancelled() => Side::ShuttingDown,
                () = lost.cancelled() => Side::TunnelLost,
                end = &mut to_local => Side::Remote(end),
            }
        } else {
            first
        }
    };
    let _ = timeout(CLOSE_WAIT, async {
        match end {
            Side::Remote(End::Close(frame)) => {
                let _ = tokio::join!(
                    remote.flush(),
                    close_peer(&mut local, forwarded_close(frame))
                );
            }
            Side::Local(End::Close(frame)) => {
                let _ = tokio::join!(
                    local.flush(),
                    close_peer(&mut remote, forwarded_close(frame))
                );
            }
            Side::TunnelLost
            | Side::Remote(End::Lost | End::TooLarge)
            | Side::Local(End::WriteFailed) => {
                close_peer(
                    &mut local,
                    close(CloseCode::Error, "Upstream connection lost"),
                )
                .await;
            }
            Side::Local(End::TooLarge) => {
                let _ = tokio::join!(
                    close_peer(&mut local, close(CloseCode::Size, "Message exceeds 16 MiB")),
                    close_peer(&mut remote, close(CloseCode::Normal, "")),
                );
            }
            Side::Local(End::Lost) => close_peer(&mut remote, close(CloseCode::Normal, "")).await,
            Side::Remote(End::WriteFailed) => {
                close_peer(
                    &mut remote,
                    close(CloseCode::Error, "Downstream connection lost"),
                )
                .await;
            }
            Side::ShuttingDown => {
                let _ = tokio::join!(
                    close_peer(&mut local, close(CloseCode::Away, "Gateway shutting down")),
                    close_peer(&mut remote, close(CloseCode::Away, "Gateway shutting down")),
                );
            }
        }
    })
    .await;
}

#[cfg(test)]
#[path = "tests/ws.rs"]
mod tests;
