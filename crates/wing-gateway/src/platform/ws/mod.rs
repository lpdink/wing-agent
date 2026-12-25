//! WebSocket transport and its connection-scoped routing table.

use std::{
    future::Future,
    pin::Pin,
    sync::{Arc, Mutex},
    time::Duration,
};

use axum::{
    Extension, Router,
    body::Body,
    extract::{OriginalUri, Request, State},
    response::{IntoResponse, Response},
    routing::get,
};
use http::{HeaderMap, StatusCode, Uri, Version, header};
use hyper_util::rt::TokioIo;
use tokio_tungstenite::{
    WebSocketStream,
    tungstenite::{
        handshake::server::create_response_with_body,
        protocol::{Role, WebSocketConfig},
    },
};
use tokio_util::task::TaskTracker;

use crate::boundary::{CancellationToken, Result, session::SessionPort, tools::ToolHosts};

use crate::config::fleet::HandshakeLimits;

use super::policy::AuthorizedUpgrade;

mod connection;
mod deflate;
mod delivery;
mod ingress;
mod io;
mod queue;
mod registry;
mod wire;

pub use registry::{MetricsSnapshot, Registry};

/// The shared HTTP policy checks setup state, authentication and Origin before admission.
/// A successful `true` denotes the restricted `tool_runtime` role.
pub type HandshakeAuth = Arc<dyn Fn(&HeaderMap, &Uri) -> Result<bool> + Send + Sync>;

pub use crate::boundary::RequestErrorCode;

pub struct Dependencies {
    pub authenticate: HandshakeAuth,
    pub sessions: Option<Arc<dyn SessionPort>>,
    pub tool_hosts: Option<Arc<dyn ToolHosts>>,
}

#[derive(Clone, Copy)]
struct Limits {
    outbound_bytes: usize,
    inbound_message: usize,
    frame_bytes: usize,
    write_timeout: Duration,
    ping_interval: Duration,
    ping_timeout: Duration,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            outbound_bytes: queue::MAX_PENDING_EVENT_BYTES,
            inbound_message: wire::HARD_FRAME_BYTES,
            frame_bytes: wire::SOFT_FRAME_BYTES,
            write_timeout: Duration::from_secs(60),
            ping_interval: Duration::from_secs(20),
            ping_timeout: Duration::from_secs(20),
        }
    }
}

struct Transport {
    dependencies: Dependencies,
    metrics: Option<Arc<crate::services::ops::Metrics>>,
    registry: Arc<Registry>,
    limits: Limits,
    reuse_request_policy: bool,
}

/// Construct a router for `platform::serve` and the registry shared with HTTP routes.
/// The registry implements `ConnectionRegistry`, `EventSink` and `Shutdown`.
pub fn new(dependencies: Dependencies) -> (Router, Arc<Registry>) {
    with_limits(dependencies, Limits::default(), false)
}

pub(super) fn with_request_policy(dependencies: Dependencies) -> (Router, Arc<Registry>) {
    with_limits(dependencies, Limits::default(), true)
}

fn with_limits(
    dependencies: Dependencies,
    limits: Limits,
    reuse_request_policy: bool,
) -> (Router, Arc<Registry>) {
    let registry = Arc::new(Registry::new(limits));
    (
        mount(
            dependencies,
            registry.clone(),
            limits,
            reuse_request_policy,
            None,
        ),
        registry,
    )
}

pub(super) fn process_registry() -> Arc<Registry> {
    Arc::new(Registry::new(Limits::default()))
}

pub(super) fn runtime_route(
    dependencies: Dependencies,
    registry: Arc<Registry>,
    metrics: Arc<crate::services::ops::Metrics>,
) -> Router {
    mount(
        dependencies,
        registry,
        Limits::default(),
        true,
        Some(metrics),
    )
}

fn mount(
    dependencies: Dependencies,
    registry: Arc<Registry>,
    limits: Limits,
    reuse_request_policy: bool,
    metrics: Option<Arc<crate::services::ops::Metrics>>,
) -> Router {
    let state = Arc::new(Transport {
        dependencies,
        metrics,
        registry,
        limits,
        reuse_request_policy,
    });
    Router::new().route("/ws", get(upgrade)).with_state(state)
}

type UpgradeJob = Pin<Box<dyn Future<Output = ()> + Send>>;

#[derive(Clone)]
pub struct UpgradeOwner {
    stop: CancellationToken,
    job: Arc<Mutex<Option<UpgradeJob>>>,
    cpu: TaskTracker,
}

impl UpgradeOwner {
    pub(super) fn new(stop: CancellationToken, cpu: TaskTracker) -> Self {
        Self {
            stop,
            job: Arc::default(),
            cpu,
        }
    }

    /// Gives a vetted upgrade to the HTTP connection owner. The driver must observe `stop`
    /// and join any work it starts before returning. The handler validates the handshake first.
    pub fn register<F, Fut>(
        &self,
        request: &mut Request,
        driver: F,
    ) -> std::result::Result<(), StatusCode>
    where
        F: FnOnce(hyper::upgrade::Upgraded, CancellationToken) -> Fut + Send + 'static,
        Fut: Future<Output = ()> + Send + 'static,
    {
        if self.stop.is_cancelled() {
            return Err(StatusCode::SERVICE_UNAVAILABLE);
        }
        if request.extensions().get::<AuthorizedUpgrade>().is_none() {
            return Err(StatusCode::FORBIDDEN);
        }
        let mut job = self.job.lock().unwrap();
        if job.is_some() {
            return Err(StatusCode::CONFLICT);
        }
        let upgraded = request
            .extensions_mut()
            .remove::<hyper::upgrade::OnUpgrade>()
            .ok_or(StatusCode::UPGRADE_REQUIRED)?;
        let stop = self.stop.clone();
        *job = Some(Box::pin(async move {
            let io = tokio::select! {
                biased;
                () = stop.cancelled() => return,
                result = upgraded => match result {
                    Ok(io) => io,
                    Err(error) => {
                        tracing::debug!(%error, "WebSocket upgrade failed");
                        return;
                    }
                },
            };
            driver(io, stop).await;
        }));
        Ok(())
    }

    pub(super) fn take(&self) -> Option<UpgradeJob> {
        self.job.lock().unwrap().take()
    }
}

pub(crate) fn downstream_handshake_rejection(request: &Request) -> Option<Response> {
    let headers = request.headers();
    if request.version() != Version::HTTP_11
        || request
            .extensions()
            .get::<hyper::upgrade::OnUpgrade>()
            .is_none()
        || !headers
            .get_all(header::UPGRADE)
            .iter()
            .next_back()
            .is_some_and(|value| value.as_bytes().eq_ignore_ascii_case(b"websocket"))
        || !headers
            .get_all(header::CONNECTION)
            .iter()
            .next_back()
            .is_some_and(|value| {
                value
                    .as_bytes()
                    .split(|&byte| byte == b',')
                    .any(|token| token.trim_ascii().eq_ignore_ascii_case(b"upgrade"))
            })
    {
        return None;
    }
    let status = match HandshakeLimits::configured() {
        Ok(limits) => handshake_status(request, limits)?,
        Err(error) => {
            tracing::error!(%error, "cannot initialize WebSocket handshake limits");
            StatusCode::INTERNAL_SERVER_ERROR
        }
    };
    Some((status, [(header::CONNECTION, "close")]).into_response())
}

fn handshake_status(request: &Request, limits: &HandshakeLimits) -> Option<StatusCode> {
    // Uvicorn reconstructs the line with one space per separator and HTTP/1.1.
    // A fragment removed by http::Uri can only make the original target longer.
    let uri = request
        .extensions()
        .get::<OriginalUri>()
        .map_or(request.uri(), |uri| &uri.0);
    let target = uri.path_and_query().map_or(0, |path| path.as_str().len());
    let scheme = uri.scheme_str().map_or(0, |scheme| scheme.len() + 3);
    let authority = uri
        .authority()
        .map_or(0, |authority| authority.as_str().len());
    if !limits.allows_line(
        request.method().as_str().len() + target + scheme + authority + b"  HTTP/1.1\r\n".len(),
    ) {
        return Some(StatusCode::URI_TOO_LONG);
    }

    let headers = request.headers();
    // httptools and Hyper both strip surrounding OWS. Hyper may collapse Content-Length rows.
    if !limits.allows_count(headers.len())
        || headers.iter().any(|(name, value)| {
            !limits.allows_line(name.as_str().len() + value.as_bytes().len() + b": \r\n".len())
        })
    {
        return Some(StatusCode::REQUEST_HEADER_FIELDS_TOO_LARGE);
    }
    if headers.contains_key(header::TRANSFER_ENCODING)
        || headers
            .get_all(header::CONTENT_LENGTH)
            .iter()
            .any(|value| value.as_bytes() != b"0")
    {
        return Some(StatusCode::BAD_REQUEST);
    }
    // SansIO passes the absolute target to ASGI as its path, so it cannot match a WS route.
    uri.scheme().is_some().then_some(StatusCode::FORBIDDEN)
}

async fn upgrade(
    State(state): State<Arc<Transport>>,
    owner: Option<Extension<UpgradeOwner>>,
    mut request: Request,
) -> Response {
    let shared = request
        .extensions()
        .get::<AuthorizedUpgrade>()
        .filter(|_| state.reuse_request_policy);
    let tool_only = match shared {
        Some(AuthorizedUpgrade(tool_only)) => *tool_only,
        None => match (state.dependencies.authenticate)(request.headers(), request.uri()) {
            Ok(tool_only) => {
                request
                    .extensions_mut()
                    .insert(AuthorizedUpgrade(tool_only));
                tool_only
            }
            Err(error) => {
                tracing::debug!(kind = ?error.kind, "WebSocket handshake denied by gateway policy");
                return StatusCode::FORBIDDEN.into_response();
            }
        },
    };
    let Some(Extension(owner)) = owner else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    if let Some(response) = downstream_handshake_rejection(&request) {
        return response;
    }
    let Ok(mut response) = create_response_with_body(&request, Body::empty) else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    let compression = match deflate::negotiate(request.headers()) {
        Ok(Some((header, deflate))) => {
            response
                .headers_mut()
                .insert(http::header::SEC_WEBSOCKET_EXTENSIONS, header);
            Some(deflate)
        }
        Ok(None) => None,
        Err(()) => return StatusCode::BAD_REQUEST.into_response(),
    };
    let declared = request.uri().query().and_then(|query| {
        url::form_urlencoded::parse(query.as_bytes())
            .filter(|(key, _)| key == "client_id")
            .last()
            .map(|(_, value)| value.into_owned())
            .filter(|value| !value.is_empty())
    });
    let (lease, outbox) = match state.registry.reserve(declared, tool_only) {
        Ok(reservation) => reservation,
        Err(error) => return error.into_response(),
    };
    let cpu = owner.cpu.clone();
    let registered = owner.register(&mut request, move |io, stop| async move {
        if lease.client.closed.is_cancelled() {
            return;
        }
        let config = WebSocketConfig::default()
            .read_buffer_size(16 * 1024)
            .max_message_size(Some(state.limits.inbound_message))
            .max_frame_size(Some(state.limits.inbound_message))
            .accept_unmasked_frames(compression.is_some());
        let gate = Arc::new(io::WriteGate::default());
        let io = io::GuardedIo {
            io: TokioIo::new(io),
            gate: gate.clone(),
            ingress: Some(ingress::Ingress::new(
                state.limits.inbound_message,
                compression,
                state.registry.clone(),
                cpu.clone(),
            )),
        };
        let socket = WebSocketStream::from_raw_socket(io, Role::Server, Some(config)).await;
        connection::run(socket, state, lease, outbox, stop, (cpu, gate)).await;
    });
    registered.map_or_else(IntoResponse::into_response, |()| response)
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod handshake_tests {
    use super::*;

    #[test]
    fn visible_request_target_includes_absolute_authority_and_crlf() {
        let mut request = Request::builder()
            .uri("http://localhost/ws?key=value")
            .body(Body::empty())
            .unwrap();
        let mut limits = HandshakeLimits {
            count: 128.into(),
            line: b"GET http://localhost/ws?key=value HTTP/1.1\r\n"
                .len()
                .into(),
            body: 0.into(),
        };
        assert_eq!(
            handshake_status(&request, &limits),
            Some(StatusCode::FORBIDDEN)
        );
        limits.line -= 1;
        assert_eq!(
            handshake_status(&request, &limits),
            Some(StatusCode::URI_TOO_LONG)
        );
        *request.uri_mut() = "/ws?key=value#removed".parse().unwrap();
        limits.line = b"GET /ws?key=value HTTP/1.1\r\n".len().into();
        assert_eq!(handshake_status(&request, &limits), None);
    }

    #[test]
    fn reconstructed_fields_count_each_visible_value_and_require_exact_zero_body() {
        let mut request = Request::builder()
            .uri("/ws")
            .header("x", "long enough for one line")
            .header("X", "same name counts again")
            .header(header::CONTENT_LENGTH, "0")
            .body(Body::empty())
            .unwrap();
        let mut limits = HandshakeLimits {
            count: 3.into(),
            line: b"x: long enough for one line\r\n".len().into(),
            body: (-1).into(),
        };
        assert_eq!(handshake_status(&request, &limits), None);
        limits.line -= 1;
        assert_eq!(
            handshake_status(&request, &limits),
            Some(StatusCode::REQUEST_HEADER_FIELDS_TOO_LARGE)
        );
        limits.line = 8192.into();
        limits.count -= 1;
        assert_eq!(
            handshake_status(&request, &limits),
            Some(StatusCode::REQUEST_HEADER_FIELDS_TOO_LARGE)
        );
        limits.count = 10.into();
        request
            .headers_mut()
            .insert(header::CONTENT_LENGTH, "00".parse().unwrap());
        assert_eq!(
            handshake_status(&request, &limits),
            Some(StatusCode::BAD_REQUEST)
        );
        request.headers_mut().remove(header::CONTENT_LENGTH);
        request
            .headers_mut()
            .insert(header::TRANSFER_ENCODING, "chunked".parse().unwrap());
        assert_eq!(
            handshake_status(&request, &limits),
            Some(StatusCode::BAD_REQUEST)
        );
    }
}
