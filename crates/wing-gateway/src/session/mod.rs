//! Session ownership and its HTTP adapters.

pub mod api;
pub mod http;

mod owner;
pub(crate) mod wake_write;

pub use owner::{
    DreamBridge, DreamGuard, DreamSnapshot, DreamSnapshotSource, FeedbackDelivery,
    IntegratedServices, SessionBridges, SessionDream, Sessions, WakeRejection, new, new_integrated,
    new_with_bridges,
};

use std::sync::Arc;

use crate::boundary::event::ConnectionRegistry;

/// Mounts the session routes over the same owner used by the gateway's other ports.
pub fn routes(sessions: Arc<Sessions>, connections: Arc<dyn ConnectionRegistry>) -> axum::Router {
    http::owner_routes(sessions, connections)
}
