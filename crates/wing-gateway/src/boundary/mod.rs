//! Ports shared by gateway domains. HTTP, WS and disk serialization stay with their owners.

use std::pin::Pin;

use futures_util::Stream;
use thiserror::Error;

pub mod agent;
pub mod config;
pub mod event;
pub(crate) mod json;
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
    Forbidden,
    SessionArchived,
    Conflict,
    Overloaded,
    Unavailable,
    TimedOut,
    Cancelled,
    Lagged,
    WriteUncertain,
    HistoryChanged,
    HistoryShrank,
    HistoryTooLarge,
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

/// A public machine code that can be attached without changing the error classification.
#[derive(Debug, Error)]
#[error("request error code: {0}")]
pub struct RequestErrorCode(pub &'static str);

impl GatewayError {
    pub fn new(kind: ErrorKind, detail: impl Into<String>) -> Self {
        Self {
            kind,
            detail: detail.into(),
            source: None,
        }
    }

    pub fn with_code(mut self, code: &'static str) -> Self {
        let code = RequestErrorCode(code);
        self.source = Some(match self.source.take() {
            Some(source) => source.context(code),
            None => code.into(),
        });
        self
    }

    pub fn code(&self) -> Option<&'static str> {
        self.source
            .as_ref()?
            .downcast_ref::<RequestErrorCode>()
            .map(|code| code.0)
    }
}

/// Domain-owned jobs return after cancellation, cleanup and joining their children.
#[async_trait::async_trait]
pub trait BackgroundService: Send + Sync {
    async fn run(&self, stop: CancellationToken) -> Result<()>;
}

#[async_trait::async_trait]
pub trait Shutdown: Send + Sync {
    fn shutdown_name(&self) -> &'static str {
        std::any::type_name::<Self>()
    }

    /// Stops admission and joins owned work before returning.
    async fn shutdown(&self) -> Result<()>;
}

pub struct Managed<T: ?Sized> {
    pub port: std::sync::Arc<T>,
    pub shutdown: std::sync::Arc<dyn Shutdown>,
}
