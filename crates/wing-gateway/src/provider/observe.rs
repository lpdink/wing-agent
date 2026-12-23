use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use tokio::sync::oneshot;

use crate::boundary::{
    ErrorKind, ResultStream,
    provider::{ModelFrame, ModelProgress, Usage},
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FailureClass {
    Closed,
    HeaderTimeout,
    InvalidGeneration,
    StreamError,
    StreamIdle,
    TotalTimeout,
    Http429,
    Http5xx,
    Http4xx,
    Timeout,
    Connect,
    Other,
}

impl FailureClass {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Closed => "closed",
            Self::HeaderTimeout => "header_timeout",
            Self::InvalidGeneration => "invalid_generation",
            Self::StreamError => "stream_error",
            Self::StreamIdle => "stream_idle",
            Self::TotalTimeout => "total_timeout",
            Self::Http429 => "http_429",
            Self::Http5xx => "http_5xx",
            Self::Http4xx => "http_4xx",
            Self::Timeout => "timeout",
            Self::Connect => "connect",
            Self::Other => "other",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RetryPolicy {
    pub max_retries: u32,
    pub max_delay: Duration,
}

impl RetryPolicy {
    pub fn delay_after(self, attempt: u32) -> Duration {
        Duration::from_secs(3u64 << attempt.saturating_sub(1).min(40)).min(self.max_delay)
    }
}

#[derive(Clone, Debug)]
pub struct RetryNotice {
    pub attempt: u32,
    /// BASE notice counts retries available, excluding the initial request.
    pub max_attempts: u32,
    pub delay: Duration,
    pub class: FailureClass,
    pub detail: String,
}

pub struct RetryDelivery {
    pub notice: RetryNotice,
    pub(super) delivered: oneshot::Sender<()>,
}

impl RetryDelivery {
    /// Confirms handoff to the local notice publisher, allowing backoff to begin.
    pub fn acknowledge(self) {
        let _ = self.delivered.send(());
    }
}

pub enum ProviderFrame {
    Model(ModelFrame),
    Retry(RetryDelivery),
}

pub struct ProviderCall {
    pub frames: ResultStream<ProviderFrame>,
    pub progress: Arc<dyn ModelProgress>,
}

pub struct CallIdentity {
    pub provider: String,
    pub model: String,
    pub session_id: Option<String>,
    pub request_id: Option<String>,
}

pub enum CallObservation<'a> {
    Retry(&'a RetryNotice),
    Completed {
        usage: &'a Usage,
        elapsed: Duration,
        usage_elapsed: Option<Duration>,
    },
    Failed {
        class: FailureClass,
        elapsed: Duration,
    },
    Incomplete {
        elapsed: Duration,
    },
    Cancelled {
        elapsed: Duration,
    },
}

/// A synchronous, nonblocking handoff to a metrics owner.
pub trait ProviderObserver: Send + Sync {
    fn observe(&self, call: &CallIdentity, observation: CallObservation<'_>);
}

pub(super) struct Observation<'a> {
    pub(super) observer: Option<&'a dyn ProviderObserver>,
    pub(super) identity: &'a CallIdentity,
    pub(super) started: Instant,
}

impl Observation<'_> {
    pub(super) fn report(&self, observation: CallObservation<'_>) {
        if let Some(observer) = self.observer {
            observer.observe(self.identity, observation);
        }
    }

    pub(super) fn failed(&self, error: &crate::boundary::GatewayError) {
        let elapsed = self.started.elapsed();
        if error.kind == ErrorKind::Cancelled {
            self.report(CallObservation::Cancelled { elapsed });
        } else if super::is_incomplete_generation(error) {
            self.report(CallObservation::Incomplete { elapsed });
        } else {
            self.report(CallObservation::Failed {
                class: super::transport::failure_class(error),
                elapsed,
            });
        }
    }
}
