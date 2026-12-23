//! Owned PTY lifecycles and the terminal HTTP and WebSocket surface.

mod history;
mod process;
mod routes;
mod service;
mod viewer;

pub use routes::{UpgradeJob, UpgradeOwner};
pub(super) use routes::{http_routes, ws_routes};
pub use service::{ReapCounts, Terminals};

#[cfg(test)]
mod tests;
