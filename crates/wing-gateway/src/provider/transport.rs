use std::{
    sync::{Arc, OnceLock},
    time::{Duration, Instant},
};

use bytes::{Bytes, BytesMut};
use reqwest::{
    Client, Response, Url,
    header::{HeaderMap, HeaderValue},
};
use serde_json::Value;
use tokio::{
    sync::{Semaphore, mpsc},
    time::{Instant as Deadline, timeout, timeout_at},
};
use tokio_util::task::TaskTracker;

use crate::boundary::{
    ErrorKind, GatewayError, Result,
    config::{ProviderConfig, ProviderProtocol},
    provider::ModelFrame,
};

use super::{
    budget::ResponseBudget,
    decode::{Attempt, Pending, Progress, anthropic_input},
    wire::Payload,
};

const MAX_RESPONSE_BYTES: usize = 64 << 20;
const MAX_EVENT_BYTES: usize = 4 << 20;
const STREAM_IDLE: Duration = Duration::from_secs(120);
const INLINE_EVENT_BYTES: usize = 32 << 10;

pub(super) struct Transport {
    pub(super) config: Arc<ProviderConfig>,
    endpoint: Url,
    headers: HeaderMap,
    client: OnceLock<Option<Client>>,
    connections: Semaphore,
    keepalive: usize,
    first_chunk: Duration,
    total: Duration,
    retries: u32,
    max_delay: Duration,
}

fn config_error(field: &'static str) -> GatewayError {
    GatewayError::new(
        ErrorKind::InvalidInput,
        format!("invalid upstream provider configuration ({field})"),
    )
}

impl Transport {
    pub(super) fn new(config: Arc<ProviderConfig>, preset: &str) -> Result<Self> {
        let mut endpoint = Url::parse(&config.base_url).map_err(|_| config_error("base_url"))?;
        if !matches!(endpoint.scheme(), "http" | "https")
            || endpoint.host().is_none()
            || !endpoint.username().is_empty()
            || endpoint.password().is_some()
        {
            return Err(config_error("base_url"));
        }
        let protocol = config.protocol;
        let suffix = if protocol == ProviderProtocol::OpenAi {
            "chat/completions"
        } else {
            "v1/messages"
        };
        {
            let mut segments = endpoint
                .path_segments_mut()
                .map_err(|_| config_error("base_url"))?;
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
        let seconds = |field: &'static str, default: f64| -> Result<Duration> {
            let number = options
                .get(field)
                .and_then(Value::as_f64)
                .unwrap_or(default);
            Duration::try_from_secs_f64(number.max(0.0))
                .ok()
                .filter(|duration| duration.as_secs() <= i32::MAX as u64)
                .ok_or_else(|| config_error(field))
        };
        let connections = match options.get("max_connections") {
            Some(Value::Null) => 100,
            Some(value) => value
                .as_u64()
                .and_then(|value| usize::try_from(value).ok())
                .filter(|&value| value > 0 && value <= Semaphore::MAX_PERMITS)
                .ok_or_else(|| config_error("max_connections"))?,
            None => 2000,
        };
        let retries = options
            .get("max_retries")
            .and_then(Value::as_i64)
            .unwrap_or(10)
            .max(0);
        Ok(Self {
            endpoint,
            headers,
            client: OnceLock::new(),
            connections: Semaphore::new(connections),
            keepalive: connections.min(20),
            first_chunk: seconds("timeout_first_chunk", 300.0)?,
            total: seconds("timeout_total", 600.0)?,
            retries: u32::try_from(retries)
                .ok()
                .filter(|&n| n < u32::MAX)
                .ok_or_else(|| config_error("max_retries"))?,
            max_delay: seconds("max_retry_delay", 180.0)?,
            config,
        })
    }

    pub(super) fn prepare(&self) -> Result<()> {
        self.client
            .get_or_init(|| {
                Client::builder()
                    .redirect(reqwest::redirect::Policy::none())
                    .retry(reqwest::retry::never())
                    .connect_timeout(Duration::from_secs(5))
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

    pub(super) async fn run(&self, call: Call<'_>) -> Result<()> {
        let mut attempt = 1;
        loop {
            let budget = Arc::new(ResponseBudget::new(call.incoming_bytes.clone()));
            let slot = call.frames.reserve().await.map_err(|_| disconnected())?;
            {
                let mut state = call.progress.0.lock().expect("model progress lock");
                *state = Default::default();
                state.number = Some(attempt);
                state.budget = Some(budget.clone());
                state.usage.model = call.model.into();
                slot.send(QueuedFrame {
                    frame: ModelFrame::AttemptStarted(attempt),
                    _budget: budget.clone(),
                });
            }
            match self.attempt(&call, &budget).await {
                Ok(()) => return Ok(()),
                Err(failure) if failure.retry && attempt <= self.retries => {
                    let delay =
                        Duration::from_secs(3u64 << (attempt - 1).min(40)).min(self.max_delay);
                    tracing::warn!(attempt, retries = self.retries, delay_seconds = delay.as_secs_f64(), error = %failure.error, "upstream model request will retry");
                    tokio::time::sleep(delay).await;
                    attempt += 1;
                }
                Err(failure) => return Err(failure.error),
            }
        }
    }

    async fn attempt(&self, call: &Call<'_>, budget: &Arc<ResponseBudget>) -> AttemptResult<()> {
        // Pool wait contributes to upstream timing and the header or sync deadline.
        let sent = Instant::now();
        let deadline = Deadline::now()
            + if call.streaming {
                self.first_chunk
            } else {
                self.total
            };
        let stage = if call.streaming {
            "response header"
        } else {
            "request total"
        };
        let permit = timeout_at(deadline, self.connections.acquire())
            .await
            .map_err(|_| Failure::timeout(stage))?
            .expect("provider connection pool remains open");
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
            .map_err(Failure::transport)?;
        let headers_arrived = Instant::now();
        if !response.status().is_success() {
            let error_budget = if call.streaming {
                Duration::from_secs(1)
            } else {
                deadline
                    .saturating_duration_since(Deadline::now())
                    .min(Duration::from_secs(1))
            };
            return Err(status_failure(response, call.model, error_budget).await);
        }
        let anthropic = self.config.protocol == ProviderProtocol::Anthropic;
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
                    value.len() <= 512
                        && (self.config.api_key.is_empty() || !value.contains(&self.config.api_key))
                })
                .unwrap_or_default()
                .into();
        }
        let finished = if call.streaming {
            stream_response(response, call, budget, anthropic, sent, headers_arrived).await?
        } else {
            let data = timeout_at(deadline, collect(response, budget))
                .await
                .map_err(|_| Failure::timeout(stage))??;
            drop(permit);
            let decode = call.offload(budget, move || {
                let raw = std::str::from_utf8(&data)
                    .map_err(|_| Failure::protocol("invalid upstream JSON response"))?;
                let parsed = serde_json::from_str::<Value>(raw)
                    .map_err(|_| Failure::protocol("invalid upstream JSON response"))?;
                if !parsed.is_object() {
                    return Err(Failure::protocol("invalid upstream JSON response"));
                }
                if let Some(mut error) = event_failure("", &parsed) {
                    error.retry = false;
                    return Err(error);
                }
                let mut state = Attempt::default();
                state.sync(&parsed, raw, anthropic);
                Ok(state)
            });
            let mut parsed = timeout_at(deadline, decode)
                .await
                .map_err(|_| Failure::timeout(stage))???;
            let finished = Instant::now();
            {
                let mut state = call.progress.0.lock().expect("model progress lock");
                parsed.number = state.number;
                parsed.budget = state.budget.take();
                parsed.usage.model = std::mem::take(&mut state.usage.model);
                parsed.usage.request_id = std::mem::take(&mut state.usage.request_id);
                *state = parsed;
            }
            return complete(call, budget, sent, finished, finished).await;
        };
        drop(permit);
        complete(call, budget, sent, headers_arrived, finished).await
    }
}

pub(super) struct QueuedFrame {
    pub(super) frame: ModelFrame,
    _budget: Arc<ResponseBudget>,
}

pub(super) struct Call<'a> {
    pub(super) progress: &'a Progress,
    pub(super) frames: &'a mpsc::Sender<QueuedFrame>,
    pub(super) payload: &'a Payload,
    pub(super) model: &'a str,
    pub(super) streaming: bool,
    pub(super) tracker: &'a TaskTracker,
    pub(super) preparation: &'a Arc<Semaphore>,
    pub(super) incoming_bytes: &'a Arc<Semaphore>,
}

fn disconnected() -> GatewayError {
    GatewayError::new(ErrorKind::Cancelled, "model frame consumer disconnected")
}

impl Call<'_> {
    async fn send(&self, frame: ModelFrame, budget: &Arc<ResponseBudget>) -> Result<()> {
        self.frames
            .send(QueuedFrame {
                frame,
                _budget: budget.clone(),
            })
            .await
            .map_err(|_| disconnected())
    }

    async fn offload<T: Send + 'static>(
        &self,
        budget: &Arc<ResponseBudget>,
        work: impl FnOnce() -> T + Send + 'static,
    ) -> AttemptResult<T> {
        let slot = self
            .preparation
            .clone()
            .acquire_owned()
            .await
            .expect("preparation remains open");
        let budget = budget.clone();
        self.tracker
            .spawn_blocking(move || {
                let _slot = slot;
                let _budget = budget;
                work()
            })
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

async fn complete(
    call: &Call<'_>,
    budget: &Arc<ResponseBudget>,
    sent: Instant,
    fallback: Instant,
    finished: Instant,
) -> AttemptResult<()> {
    let state = call.progress.seal();
    let mut usage = state.usage.clone();
    let first = state.first;
    usage.first_chunk_rt_ms = first.unwrap_or(fallback).duration_since(sent).as_secs_f64() * 1000.0;
    let decode = if call.streaming {
        first.map_or(0.0, |first| finished.duration_since(first).as_secs_f64())
    } else {
        finished.duration_since(sent).as_secs_f64()
    };
    usage.tokens_per_sec = if decode > 0.0 {
        usage.completion_tokens as f64 / decode
    } else {
        0.0
    };
    let tool_attempted = state.tool_attempted;
    let blocks = call.offload(budget, move || state.blocks()).await?;
    call.send(
        ModelFrame::Completed {
            blocks,
            usage,
            tool_attempted,
            cache_parts: call.payload.parts.clone(),
        },
        budget,
    )
    .await
    .map_err(Failure::from)
}

#[derive(Debug, thiserror::Error)]
#[error("upstream closed without an authoritative generation result")]
pub(super) struct IncompleteGeneration;

struct Failure {
    error: GatewayError,
    retry: bool,
}

type AttemptResult<T> = std::result::Result<T, Failure>;

impl From<GatewayError> for Failure {
    fn from(error: GatewayError) -> Self {
        Self {
            error,
            retry: false,
        }
    }
}

impl Failure {
    fn new(kind: ErrorKind, detail: impl Into<String>, retry: bool) -> Self {
        Self {
            error: GatewayError::new(kind, detail),
            retry,
        }
    }

    fn timeout(stage: &str) -> Self {
        Self::new(ErrorKind::TimedOut, format!("LLM {stage} timeout"), true)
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
        Self::new(ErrorKind::Unavailable, detail, true)
    }

    fn protocol(detail: &'static str) -> Self {
        Self::new(ErrorKind::Unavailable, detail, true)
    }

    fn incomplete() -> Self {
        let mut error = GatewayError::new(
            ErrorKind::Unavailable,
            "upstream SSE stream ended before its terminal event",
        );
        error.source = Some(IncompleteGeneration.into());
        error.into()
    }

    fn limit(detail: &'static str) -> Self {
        Self::new(ErrorKind::Unavailable, detail, false)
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
        ("context_length_exceeded", "context length exceeded"),
        ("context length", "context length exceeded"),
        ("authentication_error", "authentication rejected"),
        ("invalid_api_key", "authentication rejected"),
        ("permission_error", "permission refused"),
        ("invalid_request_error", "invalid request"),
    ]
    .into_iter()
    .find_map(|(needle, label)| phrase.contains(needle).then_some(label))
}

async fn status_failure(mut response: Response, model: &str, budget: Duration) -> Failure {
    let status = response.status().as_u16();
    let body = timeout(budget, async {
        let mut text = BytesMut::new();
        while text.len() < 4096
            && let Some(chunk) = response.chunk().await.ok().flatten()
        {
            text.extend_from_slice(&chunk[..chunk.len().min(4096 - text.len())]);
        }
        text
    })
    .await
    .unwrap_or_default();
    let problem = known_problem(&String::from_utf8_lossy(&body));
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
    Failure::new(kind, detail, retry)
}

fn event_failure(kind: &str, data: &Value) -> Option<Failure> {
    if kind != "error" && data["error"].is_null() && data["type"] != "error" {
        return None;
    }
    let payload = &data["error"];
    let problem = [
        payload["type"].as_str(),
        payload["code"].as_str(),
        payload["message"].as_str(),
        payload.as_str(),
    ]
    .into_iter()
    .flatten()
    .find_map(known_problem);
    Some(Failure::new(
        ErrorKind::Unavailable,
        problem.map_or_else(
            || "upstream model error event".into(),
            |problem| format!("upstream model error event: {problem}"),
        ),
        true,
    ))
}

async fn collect(mut response: Response, budget: &ResponseBudget) -> AttemptResult<Bytes> {
    if response
        .content_length()
        .is_some_and(|length| length > MAX_RESPONSE_BYTES as u64)
    {
        return Err(Failure::limit(
            "upstream JSON response exceeds the body limit",
        ));
    }
    let mut data = BytesMut::new();
    while let Some(chunk) = response.chunk().await.map_err(Failure::transport)? {
        if chunk.len() > MAX_RESPONSE_BYTES - data.len() {
            return Err(Failure::limit(
                "upstream JSON response exceeds the body limit",
            ));
        }
        budget.charge(chunk.len())?;
        data.extend_from_slice(&chunk);
    }
    Ok(data.freeze())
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
    received: usize,
}

impl Lines {
    fn new(response: Response) -> Self {
        Self {
            response,
            chunk: Bytes::new(),
            partial: BytesMut::new(),
            skip_lf: false,
            first: true,
            received: 0,
        }
    }

    async fn line(&mut self, budget: &ResponseBudget) -> AttemptResult<Option<Bytes>> {
        loop {
            if self.chunk.is_empty() {
                let Some(chunk) = self.response.chunk().await.map_err(Failure::transport)? else {
                    return Ok(None);
                };
                self.received = self.received.saturating_add(chunk.len());
                if self.received > MAX_RESPONSE_BYTES {
                    return Err(Failure::limit(
                        "upstream SSE response exceeds the body limit",
                    ));
                }
                budget.charge(chunk.len())?;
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
            if end > MAX_EVENT_BYTES - self.partial.len() {
                return Err(Failure::limit("upstream SSE line exceeds the event limit"));
            }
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
    fn feed(&mut self, line: &[u8]) -> AttemptResult<Option<Event>> {
        if line.is_empty() {
            let event = std::mem::take(self);
            return Ok((event.lines != 0).then_some(event));
        }
        let line = String::from_utf8_lossy(line);
        let (field, value) = line.split_once(':').unwrap_or((&line, ""));
        let value = value.strip_prefix(' ').unwrap_or(value);
        match field {
            "event" => self.kind = value.into(),
            "data" => {
                let separator = usize::from(self.lines != 0);
                if value.len() + separator > MAX_EVENT_BYTES - self.data.len() {
                    return Err(Failure::limit("upstream SSE event exceeds the event limit"));
                }
                if separator != 0 {
                    self.data.push('\n');
                }
                self.data.push_str(value);
                self.lines += 1;
            }
            _ => (),
        }
        Ok(None)
    }
}

async fn stream_response(
    response: Response,
    call: &Call<'_>,
    budget: &Arc<ResponseBudget>,
    anthropic: bool,
    sent: Instant,
    headers: Instant,
) -> AttemptResult<Instant> {
    let mut lines = Lines::new(response);
    let mut event = Event::default();
    while let Some(line) = timeout(STREAM_IDLE, lines.line(budget))
        .await
        .map_err(|_| Failure::timeout("stream idle"))??
    {
        let Some(event) = event.feed(&line)? else {
            continue;
        };
        if event.data == "[DONE]" {
            if anthropic {
                break;
            }
            return Ok(Instant::now());
        }
        let large = event.data.len() > INLINE_EVENT_BYTES;
        let parse = move || parse_event(event, anthropic);
        let parsed = if large {
            call.offload(budget, parse).await?
        } else {
            parse()
        }?;
        let Some((data, kind, initial)) = parsed else {
            continue;
        };
        if anthropic && kind == "message_stop" {
            return Ok(Instant::now());
        }
        let mut frames = Vec::new();
        let finals = {
            let mut state = call.progress.0.lock().expect("model progress lock");
            let finals = if anthropic {
                state.anthropic(&kind, &data, initial, &mut frames)
            } else {
                state.openai(&data, &mut frames)
            };
            if !state.bounded_blocks() {
                return Err(Failure::limit(
                    "upstream model response exceeds the block count limit",
                ));
            }
            let usage = &data["usage"];
            let has_usage = if anthropic {
                kind == "message_delta" && usage.is_object()
            } else {
                usage["prompt_tokens"].is_u64()
                    || usage["completion_tokens"].is_u64()
                    || usage["prompt_tokens_details"]["cached_tokens"].is_u64()
            };
            if has_usage {
                let first = state.first;
                state.usage.first_chunk_rt_ms =
                    first.unwrap_or(headers).duration_since(sent).as_secs_f64() * 1000.0;
                if let Some(first) = first {
                    let elapsed = first.elapsed().as_secs_f64();
                    if elapsed > 0.0 {
                        state.usage.tokens_per_sec = state.usage.completion_tokens as f64 / elapsed;
                    }
                }
                frames.push(ModelFrame::Usage(state.usage.clone()));
            }
            finals
        };
        if !finals.is_empty() {
            let finals = call
                .offload(budget, move || {
                    finals.into_iter().map(|tool| tool.parse()).collect()
                })
                .await?;
            call.progress
                .0
                .lock()
                .expect("model progress lock")
                .install_finals(finals, anthropic);
        }
        for frame in frames {
            call.send(frame, budget).await?;
        }
    }
    if !anthropic
        && call
            .progress
            .0
            .lock()
            .expect("model progress lock")
            .usage
            .stop_reason
            .is_some()
    {
        return Ok(Instant::now());
    }
    Err(Failure::incomplete())
}

fn parse_event(
    event: Event,
    anthropic: bool,
) -> AttemptResult<Option<(Value, String, Option<Pending>)>> {
    let Ok(data) = serde_json::from_str::<Value>(&event.data) else {
        if event.kind == "error" {
            return Err(Failure::protocol("upstream model error event"));
        }
        return Ok(None);
    };
    if let Some(error) = event_failure(&event.kind, &data) {
        return Err(error);
    }
    if data["choices"][0]["delta"]["tool_calls"]
        .as_array()
        .is_some_and(|calls| calls.len() > 4096)
    {
        return Err(Failure::limit(
            "upstream model event exceeds the tool call count limit",
        ));
    }
    let kind = data["type"].as_str().unwrap_or(&event.kind).to_owned();
    let initial = if anthropic && kind == "content_block_start" {
        anthropic_input(&event.data, &data)
    } else {
        None
    };
    Ok(Some((data, kind, initial)))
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
