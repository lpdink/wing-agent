use std::{
    sync::{
        Arc, OnceLock,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use bytes::{Bytes, BytesMut};
use reqwest::{
    Client, Response, Url,
    header::{HeaderMap, HeaderValue},
};
use serde_json::Value;
use tokio::{
    sync::{Mutex, Notify, mpsc, oneshot},
    time::{Instant as Deadline, timeout, timeout_at},
};
use tokio_util::task::TaskTracker;

use crate::boundary::{
    ErrorKind, GatewayError, Result,
    config::{ProviderConfig, ProviderProtocol},
    provider::{ModelFrame, Usage, wait_retry},
};

use super::{
    CallObservation, FailureClass, ProviderFrame, RetryDelivery, RetryNotice, RetryPolicy,
    decode::{
        Attempt, Pending, Progress, UsagePatch, anthropic_input, parse_response, usage_patch,
    },
    observe::{GenerationEvidence, Observation},
    wire::Payload,
};

const STREAM_IDLE: Duration = Duration::from_secs(120);
const HTTP_IO_TIMEOUT: Duration = Duration::from_secs(1200);
const INLINE_EVENT_BYTES: usize = 32 << 10;

pub(super) struct Transport {
    pub(super) generation: Option<u64>,
    pub(super) config: Arc<ProviderConfig>,
    endpoint: Url,
    headers: HeaderMap,
    client: OnceLock<Option<Client>>,
    connections: Connections,
    keepalive: usize,
    pub(super) image_max_bytes: Option<u64>,
    first_chunk: Duration,
    total: Duration,
    pub(super) retry_policy: RetryPolicy,
}

struct Connections {
    available: Option<AtomicU64>,
    first_waiter: Mutex<()>,
    released: Notify,
}

impl Connections {
    fn new(max: Option<u64>) -> Self {
        Self {
            available: max.map(AtomicU64::new),
            first_waiter: Mutex::new(()),
            released: Notify::new(),
        }
    }

    async fn acquire(&self) -> Connection<'_> {
        if let Some(available) = &self.available {
            // A cancelled head waiter releases its place for the next request.
            let _head = self.first_waiter.lock().await;
            while available.load(Ordering::Relaxed) == 0 {
                self.released.notified().await;
            }
            available.fetch_sub(1, Ordering::Relaxed);
        }
        Connection(self)
    }
}

struct Connection<'a>(&'a Connections);

impl Drop for Connection<'_> {
    fn drop(&mut self) {
        if let Some(available) = &self.0.available {
            available.fetch_add(1, Ordering::Relaxed);
            self.0.released.notify_one();
        }
    }
}

fn config_error(field: &'static str) -> GatewayError {
    GatewayError::new(
        ErrorKind::InvalidInput,
        format!("invalid upstream provider configuration ({field})"),
    )
}

fn invalid_url() -> GatewayError {
    GatewayError::new(
        ErrorKind::InvalidInput,
        "InvalidURL: invalid upstream provider configuration (base_url)",
    )
}

fn seconds(config: &ProviderConfig, field: &'static str, default: f64) -> Result<Duration> {
    let number = config
        .options
        .get(field)
        .and_then(Value::as_f64)
        .unwrap_or(default);
    Duration::try_from_secs_f64(number.max(0.0))
        .ok()
        .filter(|&duration| Deadline::now().checked_add(duration).is_some())
        .ok_or_else(|| config_error(field))
}

impl Transport {
    pub(super) fn new(
        config: Arc<ProviderConfig>,
        preset: &str,
        generation: Option<u64>,
    ) -> Result<Self> {
        let mut endpoint = Url::parse(&config.base_url).map_err(|_| invalid_url())?;
        if !matches!(endpoint.scheme(), "http" | "https")
            || endpoint.host().is_none()
            || !endpoint.username().is_empty()
            || endpoint.password().is_some()
        {
            return Err(invalid_url());
        }
        let protocol = config.protocol;
        let suffix = if protocol == ProviderProtocol::OpenAi {
            "chat/completions"
        } else {
            "v1/messages"
        };
        {
            let mut segments = endpoint.path_segments_mut().map_err(|_| invalid_url())?;
            segments.pop_if_empty();
            for segment in suffix.split('/') {
                segments.push(segment);
            }
        }
        endpoint.set_fragment(None);
        let mut headers = HeaderMap::new();
        let (name, credential) = if protocol == ProviderProtocol::Anthropic {
            let version = config
                .options
                .get("anthropic_version")
                .and_then(Value::as_str)
                .unwrap_or("2023-06-01");
            headers.insert(
                "anthropic-version",
                HeaderValue::from_str(version).map_err(|_| config_error("anthropic_version"))?,
            );
            ("x-api-key", config.api_key.clone())
        } else {
            add_user_agent(&mut headers, preset)?;
            ("authorization", format!("Bearer {}", config.api_key))
        };
        let mut credential =
            HeaderValue::from_str(&credential).map_err(|_| config_error("api_key"))?;
        credential.set_sensitive(true);
        headers.insert(name, credential);
        headers.insert("content-type", HeaderValue::from_static("application/json"));
        let options = &config.options;
        // A cap beyond u64 cannot be reached by addressable connection leases.
        let connections = match options.get("max_connections") {
            Some(Value::Null) => Some(100),
            Some(value) if crate::config::provider_values::wide_positive(value) => None,
            Some(value) => Some(
                value
                    .as_u64()
                    .filter(|&value| value > 0)
                    .ok_or_else(|| config_error("max_connections"))?,
            ),
            None => Some(2000),
        };
        let image_max_bytes = match options.get("image_max_bytes") {
            // Media references carry i64 lengths, so a wider positive limit admits all of them.
            None | Some(Value::Null) => None,
            Some(value) if crate::config::provider_values::wide_positive(value) => None,
            Some(value) => Some(
                value
                    .as_u64()
                    .filter(|&value| value > 0)
                    .ok_or_else(|| config_error("image_max_bytes"))?,
            ),
        };
        Ok(Self {
            generation,
            endpoint,
            headers,
            client: OnceLock::new(),
            connections: Connections::new(connections),
            keepalive: connections.map_or(20, |count| count.min(20) as usize),
            image_max_bytes,
            first_chunk: seconds(&config, "timeout_first_chunk", 300.0)?,
            total: seconds(&config, "timeout_total", 600.0)?,
            retry_policy: RetryPolicy::from_config(&config)?,
            config,
        })
    }

    pub(super) fn prepared(
        config: Arc<ProviderConfig>,
        preset: &str,
        generation: Option<u64>,
    ) -> Result<Self> {
        let transport = Self::new(config, preset, generation)?;
        transport.prepare()?;
        Ok(transport)
    }

    pub(super) fn prepare(&self) -> Result<()> {
        self.client
            .get_or_init(|| {
                Client::builder()
                    .redirect(reqwest::redirect::Policy::none())
                    .retry(reqwest::retry::never())
                    .http1_only()
                    .connect_timeout(Duration::from_secs(5))
                    .read_timeout(HTTP_IO_TIMEOUT)
                    .pool_max_idle_per_host(self.keepalive)
                    .pool_idle_timeout(Duration::from_secs(5))
                    .default_headers(self.headers.clone())
                    .build()
                    .ok()
            })
            .as_ref()
            .map(|_| ())
            .ok_or_else(|| {
                GatewayError::new(
                    ErrorKind::Unavailable,
                    "could not initialize upstream HTTP transport",
                )
            })
    }

    pub(super) async fn run(&self, call: Call<'_>) -> Result<(CompletedCall, GenerationEvidence)> {
        self.retry_policy.check_initial()?;
        let mut attempt = 1;
        let mut evidence = GenerationEvidence {
            verified: true,
            tool_attempted: false,
        };
        loop {
            {
                let mut state = call.progress.0.lock().expect("model progress lock");
                let prior_tool_attempted = state.prior_tool_attempted || state.tool_attempted;
                *state = Default::default();
                state.prior_tool_attempted = prior_tool_attempted;
                state.number = Some(attempt);
                state.usage.model = call.observation.identity.model.clone();
                call.send(ProviderFrame::Model(ModelFrame::AttemptStarted(attempt)))?;
            }
            let mut verified = true;
            let result = self.attempt(&call, &mut verified).await;
            evidence.verified &= verified;
            evidence.tool_attempted |= match &result {
                Ok(completed) => completed.tool_attempted,
                Err(_) => {
                    call.progress
                        .0
                        .lock()
                        .expect("model progress lock")
                        .tool_attempted
                }
            };
            match result {
                Ok(completed) => return Ok((completed, evidence)),
                Err(failure)
                    if failure.retry && u64::from(attempt) <= self.retry_policy.max_retries =>
                {
                    call.progress
                        .0
                        .lock()
                        .expect("model progress lock")
                        .discarded = true;
                    let delay = self.retry_policy.delay_after(attempt)?;
                    let notice = RetryNotice {
                        attempt,
                        max_attempts: self.retry_policy.max_retries,
                        delay,
                        class: failure_class(&failure.error),
                        detail: failure.error.detail,
                    };
                    if call.acknowledge_retry {
                        let (delivery, accepted) = RetryDelivery::new(notice.clone());
                        call.send(ProviderFrame::Retry(delivery))?;
                        accepted.await.map_err(|_| disconnected())?;
                    }
                    call.observation.report(CallObservation::Retry(&notice));
                    tracing::warn!(attempt, retries = self.retry_policy.max_retries, delay_seconds = delay, class = notice.class.as_str(), error = %notice.detail, "upstream model request will retry");
                    wait_retry(delay).await;
                    attempt += 1;
                }
                Err(failure) => return Err(failure.error),
            }
        }
    }

    async fn attempt(&self, call: &Call<'_>, verified: &mut bool) -> AttemptResult<CompletedCall> {
        // Pool wait contributes to upstream timing and the header or sync deadline.
        let protocol = if self.config.protocol == ProviderProtocol::Anthropic {
            "anthropic"
        } else {
            "openai_compat"
        };
        let model = safe_model_label(&call.observation.identity.model);
        tracing::info!(provider = %call.observation.identity.provider.escape_debug(), model = %model,
            "[BEGIN] {protocol} call {model} with {} stream:{}", call.payload.message_count, call.streaming);
        let sent = Instant::now();
        let duration = if call.streaming {
            self.first_chunk
        } else {
            self.total
        };
        let deadline = Deadline::now().checked_add(duration).ok_or_else(|| {
            config_error(if call.streaming {
                "timeout_first_chunk"
            } else {
                "timeout_total"
            })
        })?;
        let stage = if call.streaming {
            "response header"
        } else {
            "request total"
        };
        let permit = timeout_at(
            deadline,
            timeout(HTTP_IO_TIMEOUT, self.connections.acquire()),
        )
        .await
        .map_err(|_| Failure::timeout(stage))?
        .map_err(|_| Failure::timeout("HTTP pool"))?;
        let client = self
            .client
            .get()
            .and_then(Option::as_ref)
            .expect("prepared HTTP transport");
        let mut request = client
            .post(self.endpoint.clone())
            .body(call.payload.body.clone());
        if call.payload.thinking_beta {
            request = request.header("anthropic-beta", "interleaved-thinking-2025-05-14");
        }
        let response = timeout_at(deadline, request.send())
            .await
            .map_err(|_| Failure::timeout(stage))?
            .map_err(|error| {
                *verified = error.is_connect();
                Failure::transport(error)
            })?;
        let headers_arrived = Instant::now();
        if response.status().is_client_error() || response.status().is_server_error() {
            let status = response.status().as_u16();
            let body = if call.streaming {
                response.bytes().await.map_err(Failure::transport)?
            } else {
                timeout_at(deadline, response.bytes())
                    .await
                    .map_err(|_| Failure::timeout(stage))?
                    .map_err(Failure::transport)?
            };
            drop(permit);
            let config = self.config.clone();
            return Err(call
                .offload(move || status_failure(status, &model, &body, &config))
                .await?);
        }
        let anthropic = self.config.protocol == ProviderProtocol::Anthropic;
        if call.streaming {
            tracing::info!("[DONE] {protocol} response header received");
        }
        let header = if anthropic {
            "request-id"
        } else {
            "x-request-id"
        };
        {
            let mut state = call.progress.0.lock().expect("model progress lock");
            state.usage.request_id = response
                .headers()
                .get(header)
                .and_then(|value| value.to_str().ok())
                .filter(|value| {
                    self.config.api_key.is_empty() || !value.contains(&self.config.api_key)
                })
                .unwrap_or_default()
                .into();
        }
        let finished = if call.streaming {
            let timing = ResponseTiming {
                sent,
                headers: headers_arrived,
            };
            stream_response(response, call, anthropic, timing, verified).await?
        } else {
            *verified = false;
            let data = timeout_at(deadline, response.bytes())
                .await
                .map_err(|_| Failure::timeout(stage))?
                .map_err(Failure::transport)?;
            drop(permit);
            let decode = call.offload(move || {
                let raw = std::str::from_utf8(&data)
                    .map_err(|_| Failure::protocol("invalid upstream JSON response"))?;
                let parsed = parse_response(raw, anthropic, false)
                    .map_err(|_| Failure::protocol("invalid upstream JSON response"))?;
                if !parsed.is_object() {
                    return Err(Failure::protocol("invalid upstream JSON response"));
                }
                let mut state = Attempt::default();
                if parsed["usage"].is_object() {
                    let usage = usage_patch(raw, anthropic, false)
                        .map_err(|_| Failure::protocol("invalid upstream token count"))?;
                    state.record_usage(usage, anthropic);
                }
                state.sync(&parsed, raw, anthropic);
                let error = event_failure("", &parsed);
                if let Some(error) = &error {
                    tracing::warn!(detail = %error.error.detail, "upstream sent an error in a successful model response");
                }
                let blocks = state.blocks();
                Ok((state, blocks, error.is_none()))
            });
            let (mut parsed, blocks, decoded) = decode.await??;
            let finished = Instant::now();
            tracing::info!("[DONE] {protocol} sync call");
            *verified = decoded;
            parsed.usage_at = has_reported_usage(&parsed.usage).then_some(finished);
            {
                let mut state = call.progress.0.lock().expect("model progress lock");
                parsed.number = state.number;
                parsed.usage.model = std::mem::take(&mut state.usage.model);
                parsed.usage.request_id = std::mem::take(&mut state.usage.request_id);
                *state = parsed;
            }
            return Ok(completed_call(
                call,
                &call.progress.seal(),
                blocks,
                ResponseTiming {
                    sent,
                    headers: finished,
                },
                finished,
                true,
            ));
        };
        drop(permit);
        complete(call, sent, headers_arrived, finished, anthropic).await
    }
}

pub(super) struct Delivery {
    pub(super) frame: ProviderFrame,
    pub(super) resume: Option<oneshot::Sender<()>>,
}

pub(super) struct Call<'a> {
    pub(super) progress: &'a Progress,
    pub(super) frames: &'a mpsc::UnboundedSender<Delivery>,
    pub(super) payload: &'a Payload,
    pub(super) observation: &'a Observation<'a>,
    pub(super) streaming: bool,
    pub(super) tracker: &'a TaskTracker,
    pub(super) acknowledge_retry: bool,
}

fn disconnected() -> GatewayError {
    GatewayError::new(ErrorKind::Cancelled, "model frame consumer disconnected")
}

impl Call<'_> {
    fn send(&self, frame: ProviderFrame) -> Result<()> {
        self.frames
            .send(Delivery {
                frame,
                resume: None,
            })
            .map_err(|_| disconnected())
    }

    async fn send_event(&self, frames: Vec<ModelFrame>) -> Result<()> {
        let mut frames = frames.into_iter();
        let Some(last) = frames.next_back() else {
            return Ok(());
        };
        for frame in frames {
            self.send(ProviderFrame::Model(frame))?;
        }
        // The Python generator resumes after its consumer has handled this event.
        let (resume, demand) = oneshot::channel();
        self.frames
            .send(Delivery {
                frame: ProviderFrame::Model(last),
                resume: Some(resume),
            })
            .map_err(|_| disconnected())?;
        demand.await.map_err(|_| disconnected())
    }

    async fn offload<T: Send + 'static>(
        &self,
        work: impl FnOnce() -> T + Send + 'static,
    ) -> AttemptResult<T> {
        let span = tracing::Span::current();
        self.tracker
            .spawn_blocking(move || span.in_scope(work))
            .await
            .map_err(|_| {
                Failure::new(
                    ErrorKind::Internal,
                    "upstream response decoding task failed",
                    false,
                )
            })
    }
}

pub(super) struct CompletedCall {
    blocks: Vec<crate::boundary::model::ContentBlock>,
    usage: crate::boundary::provider::Usage,
    tool_attempted: bool,
    cache_parts: Vec<crate::boundary::model::CachePart>,
    started: Instant,
    usage_elapsed: Option<Duration>,
    report_final_usage: bool,
}

impl CompletedCall {
    pub(super) fn publish(self, observation: &Observation<'_>) -> ProviderFrame {
        if self.report_final_usage
            && let Some(elapsed) = self.usage_elapsed
        {
            observation.report(CallObservation::Usage {
                usage: &self.usage,
                elapsed,
            });
        }
        observation.report(CallObservation::Completed {
            usage: &self.usage,
            elapsed: self.started.elapsed(),
            usage_elapsed: self.usage_elapsed,
        });
        ProviderFrame::Model(ModelFrame::Completed {
            blocks: self.blocks,
            usage: self.usage,
            tool_attempted: self.tool_attempted,
            cache_parts: self.cache_parts,
        })
    }
}

async fn complete(
    call: &Call<'_>,
    sent: Instant,
    fallback: Instant,
    finished: Instant,
    final_usage_at_terminal: bool,
) -> AttemptResult<CompletedCall> {
    let state = call.progress.seal();
    let sample = if final_usage_at_terminal {
        finished
    } else {
        state.usage_at.unwrap_or(finished)
    };
    let copy = state.clone();
    let blocks = call.offload(move || copy.blocks()).await?;
    Ok(completed_call(
        call,
        &state,
        blocks,
        ResponseTiming {
            sent,
            headers: fallback,
        },
        sample,
        final_usage_at_terminal,
    ))
}

fn completed_call(
    call: &Call<'_>,
    state: &Attempt,
    blocks: Vec<crate::boundary::model::ContentBlock>,
    timing: ResponseTiming,
    sample: Instant,
    report_final_usage: bool,
) -> CompletedCall {
    let ResponseTiming {
        sent,
        headers: fallback,
    } = timing;
    let mut usage = state.usage.clone();
    let first = state.first;
    usage.first_chunk_rt_ms = first.unwrap_or(fallback).duration_since(sent).as_secs_f64() * 1000.0;
    let decode = if call.streaming {
        first.map_or(0.0, |first| sample.duration_since(first).as_secs_f64())
    } else {
        sample.duration_since(sent).as_secs_f64()
    };
    usage.tokens_per_sec = if decode > 0.0 {
        usage.completion_tokens as f64 / decode
    } else {
        0.0
    };
    let started = call.observation.started;
    let reported = if report_final_usage {
        has_reported_usage(&usage)
    } else {
        state.reported_usage
    };
    let usage_elapsed = reported.then(|| sample.duration_since(started));
    CompletedCall {
        blocks,
        usage,
        // Read-only projections need retries' tool facts even when a tool emitted no delta.
        tool_attempted: state.tool_attempted
            || (!call.acknowledge_retry && state.prior_tool_attempted),
        cache_parts: call.payload.parts.to_vec(),
        started,
        usage_elapsed,
        report_final_usage,
    }
}

fn has_usage(usage: &Usage) -> bool {
    has_reported_usage(usage) || usage.cached_tokens != 0 || usage.exact_counts[2].is_some()
}

fn has_reported_usage(usage: &Usage) -> bool {
    usage.prompt_tokens != 0
        || usage.completion_tokens != 0
        || usage.exact_counts[..2].iter().any(Option::is_some)
}

#[derive(Debug, thiserror::Error)]
#[error("upstream closed without an authoritative generation result")]
pub(super) struct IncompleteGeneration;

#[derive(Debug, thiserror::Error)]
#[error("upstream context length exceeded")]
pub(super) struct ContextOverflow(FailureClass);

#[derive(Debug, thiserror::Error)]
#[error("upstream provider failure: {}", .0.as_str())]
struct Classified(FailureClass);

pub(super) fn failure_class(error: &GatewayError) -> FailureClass {
    if super::is_incomplete_generation(error) {
        return FailureClass::InvalidGeneration;
    }
    let Some(source) = error.source.as_ref() else {
        return FailureClass::Other;
    };
    if let Some(overflow) = source.downcast_ref::<ContextOverflow>() {
        return overflow.0;
    }
    source
        .downcast_ref::<Classified>()
        .map_or(FailureClass::Other, |class| class.0)
}

pub(super) fn classified_error(
    kind: ErrorKind,
    detail: impl Into<String>,
    class: FailureClass,
) -> GatewayError {
    let mut error = GatewayError::new(kind, detail);
    error.source = Some(Classified(class).into());
    error
}

struct Failure {
    error: GatewayError,
    retry: bool,
    terminal_event: bool,
}

type AttemptResult<T> = std::result::Result<T, Failure>;

impl From<GatewayError> for Failure {
    fn from(error: GatewayError) -> Self {
        Self {
            error,
            retry: false,
            terminal_event: false,
        }
    }
}

impl Failure {
    fn new(kind: ErrorKind, detail: impl Into<String>, retry: bool) -> Self {
        Self {
            error: GatewayError::new(kind, detail),
            retry,
            terminal_event: false,
        }
    }

    fn classified(
        kind: ErrorKind,
        detail: impl Into<String>,
        class: FailureClass,
        retry: bool,
    ) -> Self {
        Self {
            error: classified_error(kind, detail, class),
            retry,
            terminal_event: false,
        }
    }

    fn timeout(stage: &str) -> Self {
        let class = match stage {
            "response header" => FailureClass::HeaderTimeout,
            "request total" => FailureClass::TotalTimeout,
            "stream idle" => FailureClass::StreamIdle,
            _ => FailureClass::Timeout,
        };
        Self::classified(
            ErrorKind::TimedOut,
            format!("LLM {stage} timeout"),
            class,
            true,
        )
    }

    fn transport(error: reqwest::Error) -> Self {
        if error.is_timeout() {
            return Self::timeout("HTTP transport");
        }
        let detail = if error.is_connect() {
            "could not connect to upstream provider"
        } else {
            "upstream HTTP transport interrupted"
        };
        Self::classified(ErrorKind::Unavailable, detail, FailureClass::Connect, true)
    }

    fn protocol(detail: &'static str) -> Self {
        Self::classified(
            ErrorKind::Unavailable,
            detail,
            FailureClass::StreamError,
            true,
        )
    }

    fn incomplete() -> Self {
        let mut error = GatewayError::new(
            ErrorKind::Unavailable,
            "upstream SSE stream ended before its terminal event",
        );
        error.source = Some(IncompleteGeneration.into());
        error.into()
    }

    fn overflow(detail: impl Into<String>, class: FailureClass) -> Self {
        let mut error = GatewayError::new(ErrorKind::Unavailable, detail);
        error.source = Some(ContextOverflow(class).into());
        error.into()
    }
}

fn known_problem(value: &str) -> Option<&'static str> {
    let phrase = value.to_ascii_lowercase();
    [
        ("model not found", "model not found"),
        ("model_not_found", "model not found"),
        ("overloaded", "overloaded"),
        ("rate_limit", "rate limited"),
        ("rate limit", "rate limited"),
        ("authentication_error", "authentication rejected"),
        ("invalid_api_key", "authentication rejected"),
        ("permission_error", "permission refused"),
        ("invalid_request_error", "invalid request"),
    ]
    .into_iter()
    .find_map(|(needle, label)| phrase.contains(needle).then_some(label))
}

fn context_overflow(payload: &Value) -> bool {
    context_error_fields(
        payload["code"].as_str(),
        payload["type"].as_str(),
        payload["message"].as_str(),
    )
}

fn context_error_fields(code: Option<&str>, kind: Option<&str>, message: Option<&str>) -> bool {
    [code, kind].contains(&Some("context_length_exceeded"))
        || (kind == Some("invalid_request_error")
            && message.is_some_and(|message| {
                let message = message.trim_start();
                [
                    "prompt is too long",
                    "maximum context length exceeded",
                    "this model's maximum context length",
                    "context length exceeded",
                ]
                .iter()
                .any(|prefix| {
                    message
                        .get(..prefix.len())
                        .is_some_and(|text| text.eq_ignore_ascii_case(prefix))
                })
            }))
}

fn context_overflow_body(body: &[u8]) -> bool {
    serde_json::from_slice::<Value>(body).is_ok_and(|body| context_overflow(&body["error"]))
}

fn client_error_message(body: &[u8], config: &ProviderConfig) -> Option<String> {
    let raw_url = Url::parse(&config.base_url).ok()?;
    // A server may echo routing data with arbitrary decoding or normalization.
    if raw_url.query().is_some() || raw_url.fragment().is_some() {
        return None;
    }
    let text = std::str::from_utf8(body).ok()?.trim();
    let json = serde_json::from_str::<Value>(text).ok();
    let message = match &json {
        Some(value) => value["error"]["message"].as_str()?.trim(),
        None => text,
    };
    if message.is_empty()
        || message.len() > 240
        || !message.chars().all(|ch| {
            ch.is_alphanumeric() || matches!(ch, ' ' | '.' | ',' | '-' | '_' | '(' | ')' | '!')
        })
        || (!config.api_key.is_empty()
            && message
                .to_lowercase()
                .contains(&config.api_key.to_lowercase()))
    {
        return None;
    }
    Some(message.to_owned())
}

fn status_failure(status: u16, model: &str, body: &[u8], config: &ProviderConfig) -> Failure {
    if matches!(status, 400 | 413 | 422) && context_overflow_body(body) {
        return Failure::overflow(
            format!("LLM API error {status} for model {model}: context length exceeded"),
            FailureClass::Http4xx,
        );
    }
    let problem = known_problem(&String::from_utf8_lossy(body))
        .map(str::to_owned)
        .or_else(|| {
            matches!(status, 400 | 404 | 413 | 422)
                .then(|| client_error_message(body, config))
                .flatten()
        });
    let detail = match problem {
        Some(problem) => format!("LLM API error {status} for model {model}: {problem}"),
        None => format!("LLM API error {status} for model {model}"),
    };
    let retry = status >= 500 || matches!(status, 408 | 425 | 429);
    let kind = if status == 408 {
        ErrorKind::TimedOut
    } else {
        ErrorKind::Unavailable
    };
    let class = match status {
        429 => FailureClass::Http429,
        400..=499 => FailureClass::Http4xx,
        500..=599 => FailureClass::Http5xx,
        _ => FailureClass::Other,
    };
    Failure::classified(kind, detail, class, retry)
}

fn event_failure(kind: &str, data: &Value) -> Option<Failure> {
    if kind != "error" && data["error"].is_null() && data["type"] != "error" {
        return None;
    }
    let payload = &data["error"];
    if context_overflow(payload) {
        return Some(Failure::overflow(
            "upstream model error event: context length exceeded",
            FailureClass::StreamError,
        ));
    }
    let problem = [
        payload["type"].as_str(),
        payload["code"].as_str(),
        payload["message"].as_str(),
        payload.as_str(),
    ]
    .into_iter()
    .flatten()
    .find_map(known_problem);
    Some(Failure::classified(
        ErrorKind::Unavailable,
        problem.map_or_else(
            || "upstream model error event".into(),
            |problem| format!("upstream model error event: {problem}"),
        ),
        FailureClass::StreamError,
        true,
    ))
}

#[derive(Default)]
struct Event {
    kind: String,
    data: String,
    lines: usize,
}

struct Lines {
    response: Response,
    chunk: Bytes,
    partial: BytesMut,
    skip_lf: bool,
    first: bool,
}

impl Lines {
    fn new(response: Response) -> Self {
        Self {
            response,
            chunk: Bytes::new(),
            partial: BytesMut::new(),
            skip_lf: false,
            first: true,
        }
    }

    async fn line(&mut self) -> AttemptResult<Option<Bytes>> {
        loop {
            if self.chunk.is_empty() {
                let Some(chunk) = self.response.chunk().await.map_err(Failure::transport)? else {
                    return Ok(None);
                };
                self.chunk = chunk;
                if self.chunk.is_empty() {
                    continue;
                }
            }
            if self.skip_lf {
                if self.chunk[0] == b'\n' {
                    let _ = self.chunk.split_to(1);
                }
                self.skip_lf = false;
                if self.chunk.is_empty() {
                    continue;
                }
            }
            let newline = memchr::memchr2(b'\r', b'\n', &self.chunk);
            let end = newline.unwrap_or(self.chunk.len());
            self.partial.extend_from_slice(&self.chunk.split_to(end));
            if newline.is_some() {
                self.skip_lf = self.chunk.split_to(1)[0] == b'\r';
                let mut line = self.partial.split().freeze();
                if std::mem::take(&mut self.first) && line.starts_with(b"\xef\xbb\xbf") {
                    let _ = line.split_to(3);
                }
                return Ok(Some(line));
            }
        }
    }
}

impl Event {
    fn feed(&mut self, line: &[u8]) -> Option<Event> {
        if line.is_empty() {
            let event = std::mem::take(self);
            return (event.lines != 0).then_some(event);
        }
        let line = String::from_utf8_lossy(line);
        let (field, value) = line.split_once(':').unwrap_or((&line, ""));
        let value = value.strip_prefix(' ').unwrap_or(value);
        match field {
            "event" => self.kind = value.into(),
            "data" => {
                if self.lines != 0 {
                    self.data.push('\n');
                }
                self.data.push_str(value);
                self.lines += 1;
            }
            _ => (),
        }
        None
    }
}

struct ResponseTiming {
    sent: Instant,
    headers: Instant,
}

fn tool_facts_verifiable(anthropic: bool, kind: &str, data: &Value) -> bool {
    if anthropic {
        match kind {
            "message_start" => {
                let content = &data["message"]["content"];
                content.is_null() || content.as_array().is_some_and(Vec::is_empty)
            }
            "content_block_start" => matches!(
                data["content_block"]["type"].as_str(),
                Some("text" | "thinking" | "redacted_thinking" | "tool_use" | "server_tool_use")
            ),
            "content_block_delta" => matches!(
                data["delta"]["type"].as_str(),
                Some("text_delta" | "thinking_delta" | "signature_delta" | "input_json_delta")
            ),
            "message_delta" => data["delta"]["stop_reason"] != "tool_use",
            "content_block_stop" | "message_stop" | "ping" => true,
            _ => false,
        }
    } else {
        let choices = &data["choices"];
        let choice = &choices[0];
        let delta = &choice["delta"];
        let tools = &delta["tool_calls"];
        (choices.is_null() || choices.is_array())
            && (choice.is_null() || choice.is_object())
            && (delta.is_null() || delta.is_object())
            && (tools.is_null() || tools.is_array())
            && choice["message"].is_null()
            && !matches!(
                choice["finish_reason"].as_str(),
                Some("tool_calls" | "function_call")
            )
    }
}

async fn stream_response(
    response: Response,
    call: &Call<'_>,
    anthropic: bool,
    timing: ResponseTiming,
    verified: &mut bool,
) -> AttemptResult<Instant> {
    *verified = false;
    let mut prefix_verified = true;
    let mut lines = Lines::new(response);
    let mut event = Event::default();
    let mut terminal_at = None;
    while let Some(line) = timeout(STREAM_IDLE, lines.line())
        .await
        .map_err(|_| Failure::timeout("stream idle"))??
    {
        tokio::task::consume_budget().await;
        let large_line = line.len() > INLINE_EVENT_BYTES;
        let feed = move || {
            let utf8 = std::str::from_utf8(&line).is_ok();
            let completed = event.feed(&line);
            (utf8, event, completed)
        };
        let (utf8, next_event, completed) = if large_line {
            call.offload(feed).await?
        } else {
            feed()
        };
        event = next_event;
        prefix_verified &= utf8;
        let Some(event) = completed else {
            continue;
        };
        if event.data == "[DONE]" {
            if anthropic {
                break;
            }
            *verified = prefix_verified;
            return Ok(Instant::now());
        }
        let large = event.data.len() > INLINE_EVENT_BYTES;
        let parse = move || parse_event(event, anthropic);
        let parsed = if large {
            call.offload(parse).await?
        } else {
            parse()
        }
        .inspect_err(|failure| *verified = prefix_verified && failure.terminal_event)?;
        let Some(ParsedEvent {
            data,
            kind,
            initial,
            usage,
        }) = parsed
        else {
            prefix_verified = false;
            continue;
        };
        prefix_verified &= tool_facts_verifiable(anthropic, &kind, &data);
        if anthropic && kind == "message_stop" {
            let count = call
                .progress
                .0
                .lock()
                .expect("model progress lock")
                .usage
                .token_count(0);
            if !count.fits_python_decimal() {
                return Err(Failure::classified(
                    ErrorKind::Unavailable,
                    "invalid upstream token total for decimal conversion",
                    FailureClass::Other,
                    true,
                ));
            }
            terminal_at = Some(Instant::now());
            continue;
        }
        if terminal_at.is_some() {
            continue;
        }
        let staged = call
            .progress
            .0
            .lock()
            .expect("model progress lock")
            .stage_finals(anthropic, &kind, &data);
        // Publish all effects of the event together after its tool arguments have decoded.
        let (data, finals) = if let Some(staged) = staged {
            call.offload(move || {
                let finals = staged.parse(&data);
                (data, Some(finals))
            })
            .await?
        } else {
            (data, None)
        };
        let mut sample = (!anthropic && usage.has_counts()).then(|| usage.openai_sample());
        let mut frames = Vec::new();
        {
            let mut state = call.progress.0.lock().expect("model progress lock");
            let report_usage = if anthropic {
                kind == "message_delta" && data["usage"].is_object()
            } else {
                usage.has_counts()
            };
            if usage.has_counts() {
                state.record_usage(usage, anthropic);
            }
            if anthropic {
                state.anthropic(&kind, &data, initial, finals, &mut frames);
            } else {
                state.openai(&data, finals, &mut frames);
            }
            if report_usage {
                let sampled = Instant::now();
                if !anthropic && has_usage(&state.usage) {
                    state.usage_at = Some(sampled);
                }
                let first = state.first;
                state.usage.first_chunk_rt_ms = first
                    .unwrap_or(timing.headers)
                    .duration_since(timing.sent)
                    .as_secs_f64()
                    * 1000.0;
                if let Some(sample) = &mut sample {
                    sample.first_chunk_rt_ms = state.usage.first_chunk_rt_ms;
                }
                if let Some(first) = first {
                    let elapsed = sampled.duration_since(first).as_secs_f64();
                    if elapsed > 0.0 {
                        state.usage.tokens_per_sec = state.usage.completion_tokens as f64 / elapsed;
                    }
                }
                frames.push(ModelFrame::Usage(state.usage.clone()));
            }
        }
        if frames
            .iter()
            .any(|frame| matches!(frame, ModelFrame::Usage(_)))
            && let Some(sample) = sample.filter(has_reported_usage)
        {
            call.progress
                .0
                .lock()
                .expect("model progress lock")
                .reported_usage = true;
            call.observation.report(CallObservation::Usage {
                usage: &sample,
                elapsed: Instant::now().duration_since(call.observation.started),
            });
        }
        call.send_event(frames).await?;
    }
    *verified = prefix_verified && event.lines == 0 && lines.partial.is_empty();
    if anthropic {
        terminal_at.ok_or_else(Failure::incomplete)
    } else {
        Ok(Instant::now())
    }
}

fn safe_model_label(model: &str) -> String {
    model.chars().flat_map(char::escape_debug).collect()
}

struct ParsedEvent {
    data: Value,
    kind: String,
    initial: Option<Pending>,
    usage: UsagePatch,
}

fn parse_event(event: Event, anthropic: bool) -> AttemptResult<Option<ParsedEvent>> {
    let Ok(data) = parse_response(&event.data, anthropic, true) else {
        if event.kind == "error" {
            return Err(Failure::protocol("upstream model error event"));
        }
        return Ok(None);
    };
    if !data.is_object() {
        return Err(Failure::protocol("upstream SSE data must be a JSON object"));
    }
    // OpenAI consumes valid JSON events through [DONE] or EOF, including error envelopes.
    if anthropic && let Some(mut error) = event_failure(&event.kind, &data) {
        error.terminal_event = (data["error"].is_object() || data["error"].is_string())
            && data["choices"].is_null()
            && data["content_block"].is_null()
            && data["delta"].is_null();
        return Err(error);
    }
    let kind = data["type"].as_str().unwrap_or(&event.kind).to_owned();
    let initial = if anthropic && kind == "content_block_start" {
        anthropic_input(&event.data, &data)
    } else {
        None
    };
    let start = anthropic && kind == "message_start";
    let usage = if (start && data["message"]["usage"].is_object())
        || (!start && data["usage"].is_object())
    {
        usage_patch(&event.data, anthropic, start)
            .map_err(|_| Failure::protocol("invalid upstream token count"))?
    } else {
        UsagePatch::default()
    };
    Ok(Some(ParsedEvent {
        data,
        kind,
        initial,
        usage,
    }))
}

fn add_user_agent(headers: &mut HeaderMap, preset: &str) -> Result<()> {
    let os = std::env::consts::OS;
    let arch = match std::env::consts::ARCH {
        "aarch64" if os == "macos" => "arm64",
        "x86" => "i686",
        arch => arch,
    };
    let os = if os == "macos" { "darwin" } else { os };
    let agent = match preset {
        "opencode" => format!("opencode/1.3.17 ({os} {}; {arch})", kernel_release()),
        "qwen-code" => format!("QwenCode/0.14.3 ({os}; {arch})"),
        _ => return Err(config_error("user_agent.preset")),
    };
    let header = HeaderValue::from_str(&agent).map_err(|_| config_error("user_agent.preset"))?;
    if preset == "qwen-code" {
        headers.insert(
            "x-dashscope-cachecontrol",
            HeaderValue::from_static("enable"),
        );
        headers.insert("x-dashscope-useragent", header.clone());
        headers.insert(
            "x-dashscope-authtype",
            HeaderValue::from_static("qwen-oauth"),
        );
    }
    headers.insert("user-agent", header);
    Ok(())
}

#[cfg(unix)]
fn kernel_release() -> String {
    let mut name = std::mem::MaybeUninit::<libc::utsname>::uninit();
    // uname fills the buffer and terminates each string on success.
    unsafe {
        if libc::uname(name.as_mut_ptr()) != 0 {
            return String::new();
        }
        let name = name.assume_init();
        std::ffi::CStr::from_ptr(name.release.as_ptr())
            .to_string_lossy()
            .into_owned()
    }
}

#[cfg(not(unix))]
fn kernel_release() -> String {
    String::new()
}

#[cfg(test)]
mod tests {
    use std::pin::pin;

    use super::*;
    use serde_json::json;

    #[tokio::test]
    async fn configured_connection_slots_queue_and_release_independently_by_client() {
        for (options, max, keepalive) in [
            (json!({}), 2000, 20),
            (json!({"max_connections":null}), 100, 20),
            (json!({"max_connections":1}), 1, 1),
            (json!({"max_connections":23}), 23, 20),
        ] {
            let config = Arc::new(ProviderConfig {
                name: "fixture".into(),
                protocol: ProviderProtocol::OpenAi,
                base_url: "http://127.0.0.1:9".into(),
                api_key: "fixture".into(),
                options: options.as_object().unwrap().clone(),
            });
            let transport = Transport::new(config.clone(), "qwen-code", Some(1)).unwrap();
            let replacement = Transport::new(config, "qwen-code", Some(2)).unwrap();
            assert_eq!(transport.keepalive, keepalive);
            let mut held = Vec::new();
            for _ in 0..max {
                held.push(
                    timeout(Duration::from_secs(2), transport.connections.acquire())
                        .await
                        .unwrap_or_else(|_| {
                            panic!("pooled connection queued before reaching {max}")
                        }),
                );
            }
            assert_eq!(
                transport
                    .connections
                    .available
                    .as_ref()
                    .unwrap()
                    .load(Ordering::Relaxed),
                0
            );
            let mut cancelled = Box::pin(transport.connections.acquire());
            assert!(futures_util::poll!(&mut cancelled).is_pending());
            let mut waiting = pin!(transport.connections.acquire());
            assert!(futures_util::poll!(&mut waiting).is_pending());
            assert!(futures_util::poll!(pin!(replacement.connections.acquire())).is_ready());
            drop(cancelled);
            assert!(futures_util::poll!(&mut waiting).is_pending());
            drop(held.pop().unwrap());
            timeout(Duration::from_secs(2), waiting).await.unwrap();
        }
    }
}
