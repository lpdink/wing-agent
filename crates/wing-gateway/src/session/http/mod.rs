//! HTTP request validation, session route adaptation, and connection binding.

use std::sync::{Arc, Mutex};

use axum::{
    Router,
    routing::{get, post},
};

use super::api::SessionHttp;
use crate::boundary::{CancellationToken, event::ConnectionRegistry};

mod binding;
mod dto;
pub(crate) mod history_wire;
mod list;
pub(crate) mod replay;
mod routes;
pub(crate) use routes::{SOCKET_BIND_CANCEL, SOCKET_REBIND};
pub(crate) const SOCKET_BIND_SUPERSEDED: &str = "socket_bind_superseded";
mod wire;

#[cfg(test)]
mod tests;

#[derive(Clone)]
struct HttpState {
    sessions: Arc<dyn SessionHttp>,
    connections: Arc<dyn ConnectionRegistry>,
    bindings: binding::Connections,
    list_reset: Arc<Mutex<CancellationToken>>,
    #[cfg(test)]
    before_refresh: RefreshHook,
}

#[cfg(test)]
type RefreshHook = Arc<Mutex<Option<Box<dyn FnOnce() + Send>>>>;

/// Registers the session business endpoints for a shared owner and connection registry.
pub fn routes(sessions: Arc<dyn SessionHttp>, connections: Arc<dyn ConnectionRegistry>) -> Router {
    routes_with_list_reset(sessions, connections, Arc::default())
}

/// Mounts routes with the owner’s reload fence for in-flight list snapshots.
pub fn owner_routes(
    sessions: Arc<super::Sessions>,
    connections: Arc<dyn ConnectionRegistry>,
) -> Router {
    let list_reset = sessions.list_reset_epoch();
    routes_with_list_reset(sessions, connections, list_reset)
}

fn routes_with_list_reset(
    sessions: Arc<dyn SessionHttp>,
    connections: Arc<dyn ConnectionRegistry>,
    list_reset: Arc<Mutex<CancellationToken>>,
) -> Router {
    router(HttpState {
        sessions,
        connections,
        bindings: binding::Connections::default(),
        list_reset,
        #[cfg(test)]
        before_refresh: Arc::default(),
    })
}

fn router(state: HttpState) -> Router {
    Router::new()
        .route("/api/session/create", post(routes::create))
        .route("/api/session/resume", post(routes::resume))
        .route("/api/session/fork", post(routes::fork))
        .route("/api/session/send", post(routes::send))
        .route("/api/session/subscribe", post(routes::subscribe))
        .route("/api/session/unsubscribe", post(routes::unsubscribe))
        .route("/api/session/list", get(list::list))
        .route("/api/session/list/subscribe", post(list::subscribe))
        .route("/api/session/list/unsubscribe", post(list::unsubscribe))
        .route("/api/session/get", get(routes::get_session))
        .route("/api/session/info", get(routes::info))
        .route("/api/session/status", get(routes::status))
        .route("/api/session/branches", get(routes::branches))
        .route("/api/session/cache", get(routes::cache))
        .route("/api/session/update", post(routes::update))
        .route("/api/session/tag", post(routes::tag))
        .route("/api/session/compact", post(routes::compact))
        .route("/api/session/aside", post(routes::aside))
        .route("/api/session/interrupt", post(routes::interrupt))
        .route("/api/session/release", post(routes::release))
        .route("/api/session/rewind", post(routes::rewind))
        .route(
            "/api/session/archive",
            get(routes::archives).post(routes::archive),
        )
        .method_not_allowed_fallback(wire::method_not_allowed)
        .with_state(state)
}
