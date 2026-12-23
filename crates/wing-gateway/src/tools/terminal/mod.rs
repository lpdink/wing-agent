//! Owned PTY lifecycles and the terminal HTTP and WebSocket surface.

mod history;
mod output;
mod process;
mod routes;
mod service;
mod viewer;

pub(super) use routes::routes;
pub use service::{ReapCounts, Terminals};

#[cfg(test)]
mod tests;
