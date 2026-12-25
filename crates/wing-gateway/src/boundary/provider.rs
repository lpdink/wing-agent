use std::{sync::Arc, time::Duration};

use async_trait::async_trait;
use futures_util::TryStreamExt;
use tokio::sync::oneshot;

use crate::provider::token_count::TokenCount;

use super::{
    CancellationToken, Document, ErrorKind, GatewayError, Result, ResultStream,
    config::{ModelBinding, ProviderConfig},
    model::{CachePart, ContentBlock, ModelMessage, RequestSnapshot},
    storage::MediaReader,
};

pub struct ModelRequest {
    pub snapshot: RequestSnapshot,
    pub tail: Option<ModelMessage>,
    pub model: ModelBinding,
    pub session_id: Option<String>,
    pub media: Option<Arc<dyn MediaReader>>,
    pub thinking: Option<bool>,
    pub reasoning_effort: Option<String>,
    pub stream: bool,
    pub cache_probe: bool,
}

#[derive(Clone, Debug, Default)]
pub struct Usage {
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    pub cached_tokens: u64,
    pub first_chunk_rt_ms: f64,
    pub tokens_per_sec: f64,
    pub model: String,
    pub request_id: String,
    pub stop_reason: Option<String>,
    pub(crate) exact_counts: [Option<TokenCount>; 3],
}

impl Usage {
    pub(crate) fn token_count(&self, index: usize) -> TokenCount {
        self.exact_counts[index].clone().unwrap_or_else(|| {
            TokenCount::from_unsigned(
                [
                    self.prompt_tokens,
                    self.completion_tokens,
                    self.cached_tokens,
                ][index],
            )
        })
    }
    pub(crate) fn set_token_count(&mut self, index: usize, count: TokenCount) {
        let narrow = count.as_u64();
        *[
            &mut self.prompt_tokens,
            &mut self.completion_tokens,
            &mut self.cached_tokens,
        ][index] = narrow.unwrap_or_default();
        self.exact_counts[index] = narrow.is_none().then_some(count);
    }
}

#[derive(Clone, Debug)]
pub struct ToolDelta {
    pub id: String,
    pub name: String,
    pub args_fragment: String,
    pub is_final: bool,
}

#[derive(Default)]
pub struct StreamSnapshot {
    pub attempt: Option<u32>,
    pub blocks: Vec<ContentBlock>,
    pub pending_tools: Vec<ToolDelta>,
    pub unfinished_tool_calls: usize,
}

pub enum ModelFrame {
    AttemptStarted(u32),
    Text(String),
    Reasoning(String),
    ToolDelta(ToolDelta),
    Usage(Usage),
    Completed {
        blocks: Vec<ContentBlock>,
        usage: Usage,
        tool_attempted: bool,
        cache_parts: Vec<CachePart>,
    },
}

pub trait ModelProgress: Send + Sync {
    fn snapshot(&self) -> StreamSnapshot;

    /// The latest attempt was superseded before its retry frame could be consumed.
    fn discarded_attempt(&self) -> Option<u32> {
        None
    }

    /// The projected cache prefix used for every transport attempt of this call.
    fn cache_parts(&self) -> Option<Arc<[CachePart]>> {
        None
    }
}

pub struct ModelCall {
    pub frames: ResultStream<ModelFrame>,
    pub progress: Arc<dyn ModelProgress>,
}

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

#[derive(Clone, Debug, PartialEq)]
pub struct RetryPolicy {
    pub max_retries: TokenCount,
    max_delay: f64,
}

impl RetryPolicy {
    pub(crate) fn from_config(config: &ProviderConfig) -> Result<Self> {
        let invalid = |field| {
            GatewayError::new(
                ErrorKind::InvalidInput,
                format!("invalid upstream provider configuration ({field})"),
            )
        };
        let max_retries = match config.options.get("max_retries") {
            None => 10.into(),
            Some(value) => TokenCount::from_value(value)
                .or_else(|| {
                    crate::config::provider_values::wide_literal(value)
                        .and_then(TokenCount::integer)
                })
                .ok_or_else(|| invalid("max_retries"))?,
        };
        let max_delay = match config.options.get("max_retry_delay") {
            None => 180.0,
            Some(value) => crate::config::provider_values::retry_delay(value)
                .ok_or_else(|| invalid("max_retry_delay"))?,
        };
        Ok(Self {
            max_retries,
            max_delay,
        })
    }

    pub(crate) fn check_initial(&self) -> Result<()> {
        if self.max_retries.is_negative() {
            return Err(GatewayError::new(
                ErrorKind::Unavailable,
                "negative max_retries leaves no upstream attempts",
            ));
        }
        Ok(())
    }

    pub(crate) fn allows_retry(&self, retry: u32) -> bool {
        !self.max_retries.is_negative()
            && self
                .max_retries
                .as_u64()
                .is_none_or(|budget| u64::from(retry) <= budget)
    }

    pub fn delay_after(&self, attempt: u32) -> Result<f64> {
        let exponent = attempt.saturating_sub(1);
        // Python converts 2**exponent to binary64 before applying the configured maximum.
        if exponent > f64::MAX_EXP as u32 - 1 {
            return Err(GatewayError::new(
                ErrorKind::Unavailable,
                "retry backoff exponent cannot be represented as a float",
            ));
        }
        Ok((3.0 * 2.0_f64.powi(exponent as i32)).min(self.max_delay))
    }
}

pub(crate) async fn wait_retry(delay: f64) {
    if delay <= 0.0 {
        tokio::task::yield_now().await;
        return;
    }
    if delay == f64::INFINITY {
        return std::future::pending::<()>().await;
    }
    if let Some(deadline) = retry_deadline(delay) {
        tokio::time::sleep_until(deadline).await;
        return;
    }
    // A deadline outside the clock range still waits the full configured interval.
    let started = tokio::time::Instant::now();
    loop {
        match retry_deadline(delay - started.elapsed().as_secs_f64()) {
            Some(deadline) => return tokio::time::sleep_until(deadline).await,
            None => tokio::time::sleep(Duration::from_secs(i32::MAX as u64)).await,
        }
    }
}

fn retry_deadline(delay: f64) -> Option<tokio::time::Instant> {
    tokio::time::Instant::now().checked_add(Duration::try_from_secs_f64(delay.max(0.0)).ok()?)
}

#[derive(Clone, Debug)]
pub struct RetryNotice {
    pub attempt: u32,
    /// BASE notice counts retries available, excluding the initial request.
    pub max_attempts: TokenCount,
    pub delay: f64,
    pub class: FailureClass,
    pub detail: String,
}

pub struct RetryDelivery {
    pub notice: RetryNotice,
    delivered: oneshot::Sender<()>,
}

impl RetryDelivery {
    pub(crate) fn new(notice: RetryNotice) -> (Self, oneshot::Receiver<()>) {
        let (delivered, accepted) = oneshot::channel();
        (Self { notice, delivered }, accepted)
    }

    /// Confirms handoff to the local notice publisher, allowing backoff to begin.
    pub fn acknowledge(self) {
        let _ = self.delivered.send(());
    }
}

#[allow(
    clippy::large_enum_variant,
    reason = "Keep the frequent model delta inline instead of allocating for each frame."
)]
pub enum ProviderFrame {
    Model(ModelFrame),
    Retry(RetryDelivery),
}

pub struct ProviderCall {
    pub frames: ResultStream<ProviderFrame>,
    pub progress: Arc<dyn ModelProgress>,
}

#[async_trait]
pub trait ModelLease: Send + Sync {
    fn model(&self) -> &ModelBinding;

    fn retry_policy(&self) -> Option<RetryPolicy> {
        None
    }

    async fn generate_observed(
        &self,
        request: ModelRequest,
        request_id: Option<String>,
        cancel: CancellationToken,
    ) -> Result<ProviderCall>;
}

#[async_trait]
pub trait ModelProvider: Send + Sync + 'static {
    /// Freezes the model metadata and routing before request preparation.
    async fn prepare_model(
        self: Arc<Self>,
        installed: &ModelBinding,
        _cancel: &CancellationToken,
    ) -> Result<Arc<dyn ModelLease>> {
        Ok(Arc::new(DirectModel {
            owner: self,
            model: installed.clone(),
        }))
    }

    async fn generate(&self, request: ModelRequest, cancel: CancellationToken)
    -> Result<ModelCall>;

    /// Associates the real outer request ID with this call's observations.
    async fn generate_for_request(
        &self,
        request: ModelRequest,
        _request_id: Option<&str>,
        cancel: CancellationToken,
    ) -> Result<ModelCall> {
        self.generate(request, cancel).await
    }

    /// Ordered model frames and retry deliveries from the same call.
    async fn generate_observed(
        &self,
        request: ModelRequest,
        request_id: Option<String>,
        cancel: CancellationToken,
    ) -> Result<ProviderCall> {
        let ModelCall { frames, progress } = self
            .generate_for_request(request, request_id.as_deref(), cancel)
            .await?;
        Ok(ProviderCall {
            frames: Box::pin(frames.map_ok(ProviderFrame::Model)),
            progress,
        })
    }

    /// Policy for an independent logical generation retry budget.
    async fn generation_retry_policy(
        &self,
        configured: &ProviderConfig,
        _cancel: &CancellationToken,
    ) -> Result<RetryPolicy> {
        RetryPolicy::from_config(configured)
    }
}

struct DirectModel<P: ?Sized> {
    owner: Arc<P>,
    model: ModelBinding,
}

#[async_trait]
impl<P: ModelProvider + ?Sized> ModelLease for DirectModel<P> {
    fn model(&self) -> &ModelBinding {
        &self.model
    }

    async fn generate_observed(
        &self,
        request: ModelRequest,
        request_id: Option<String>,
        cancel: CancellationToken,
    ) -> Result<ProviderCall> {
        self.owner
            .generate_observed(request, request_id, cancel)
            .await
    }
}

pub struct CacheObservation {
    pub session_id: String,
    pub parts: Vec<CachePart>,
    pub purpose: String,
    pub model: String,
    pub provider: String,
    pub prompt_tokens: u64,
    pub cached_tokens: u64,
    pub advance_head: bool,
}

#[async_trait]
pub trait CacheLedger: Send + Sync {
    async fn record(
        &self,
        observation: CacheObservation,
        cancel: &CancellationToken,
    ) -> Result<Option<Document>>;
    async fn report(
        &self,
        session_id: &str,
        limit: usize,
        cancel: &CancellationToken,
    ) -> Result<Document>;
    async fn clear(&self, session_id: &str, cancel: &CancellationToken) -> Result<()>;
}
