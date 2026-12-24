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
    extract::{Request, State},
    response::{IntoResponse, Response},
    routing::get,
};
use http::{HeaderMap, StatusCode, Uri};
use hyper_util::rt::TokioIo;
use tokio::sync::Semaphore;
use tokio_tungstenite::{
    WebSocketStream,
    tungstenite::{
        handshake::server::create_response_with_body,
        protocol::{Role, WebSocketConfig},
    },
};
use tokio_util::task::TaskTracker;

use crate::boundary::{CancellationToken, Result, session::SessionPort, tools::ToolHosts};

use super::policy::AuthorizedUpgrade;

mod connection;
mod delivery;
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
    connections: usize,
    subscriptions: usize,
    outbound_slots: usize,
    outbound_bytes: usize,
    global_outbound_bytes: usize,
    inbound_slots: usize,
    inbound_bytes: usize,
    global_inbound_bytes: usize,
    inbound_message: usize,
    frame_bytes: usize,
    write_timeout: Duration,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            connections: 256,
            subscriptions: 256,
            outbound_slots: 1024,
            outbound_bytes: 128 * 1024 * 1024,
            global_outbound_bytes: 512 * 1024 * 1024,
            inbound_slots: 32,
            inbound_bytes: 32 * 1024 * 1024,
            global_inbound_bytes: 128 * 1024 * 1024,
            inbound_message: wire::HARD_FRAME_BYTES,
            frame_bytes: 8 * 1024 * 1024,
            write_timeout: Duration::from_secs(60),
        }
    }
}

struct Transport {
    dependencies: Dependencies,
    metrics: Option<Arc<crate::services::ops::Metrics>>,
    registry: Arc<Registry>,
    encode: Arc<Semaphore>,
    live_encode: Arc<Semaphore>,
    tool_encode: Arc<Semaphore>,
    decode: Arc<Semaphore>,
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
        encode: Arc::new(Semaphore::new(2)),
        live_encode: Arc::new(Semaphore::new(1)),
        tool_encode: Arc::new(Semaphore::new(1)),
        decode: Arc::new(Semaphore::new(2)),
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
    let Ok(response) = create_response_with_body(&request, Body::empty) else {
        return StatusCode::BAD_REQUEST.into_response();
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
            .max_write_buffer_size(wire::HARD_FRAME_BYTES + 16 * 1024)
            .max_message_size(Some(state.limits.inbound_message))
            .max_frame_size(Some(
                state.limits.inbound_message.min(wire::HARD_FRAME_BYTES),
            ));
        let gate = Arc::new(io::WriteGate::default());
        let io = io::GuardedIo {
            io: TokioIo::new(io),
            gate: gate.clone(),
        };
        let socket = WebSocketStream::from_raw_socket(io, Role::Server, Some(config)).await;
        connection::run(socket, state, lease, outbox, stop, (cpu, gate)).await;
    });
    registered.map_or_else(IntoResponse::into_response, |()| response)
}

#[cfg(test)]
mod tests;
