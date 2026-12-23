//! Ports shared by gateway domains. HTTP, WS and disk serialization stay with their owners.

use std::pin::Pin;

use futures_util::Stream;
use thiserror::Error;

pub mod agent;
pub mod config;
pub mod event;
pub mod message;
pub mod model;
pub mod provider;
pub mod services;
pub mod session;
pub mod storage;
pub mod tools;

pub use tokio_util::sync::CancellationToken;

pub type Document = serde_json::Map<String, serde_json::Value>;
pub type Result<T> = std::result::Result<T, GatewayError>;
pub type ResultStream<T> = Pin<Box<dyn Stream<Item = Result<T>> + Send + 'static>>;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ErrorKind {
    InvalidInput,
    NotFound,
    SessionArchived,
    Conflict,
    Overloaded,
    Unavailable,
    TimedOut,
    Cancelled,
    Lagged,
    WriteUncertain,
    Internal,
}

#[derive(Debug, Error)]
#[error("{detail}")]
pub struct GatewayError {
    pub kind: ErrorKind,
    pub detail: String,
    #[source]
    pub source: Option<anyhow::Error>,
}

impl GatewayError {
    pub fn new(kind: ErrorKind, detail: impl Into<String>) -> Self {
        Self {
            kind,
            detail: detail.into(),
            source: None,
        }
    }
}

/// Domain-owned jobs return after cancellation, cleanup and joining their children.
#[async_trait::async_trait]
pub trait BackgroundService: Send + Sync {
    async fn run(&self, stop: CancellationToken) -> Result<()>;
}
