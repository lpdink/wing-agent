//! Owned PTY lifecycles and the terminal HTTP and WebSocket surface.

mod blocking;
mod history;
mod process;
mod routes;
mod service;
mod viewer;
mod wire;

#[cfg(unix)]
pub(super) use routes::account_home;
pub(super) use routes::routes;
pub use service::{ReapCounts, Terminals};

#[cfg(test)]
mod tests;
