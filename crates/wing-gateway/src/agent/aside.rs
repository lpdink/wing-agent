use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::Instant,
};

use futures_util::StreamExt;
use serde_json::{Value, json};

use crate::boundary::{
    CancellationToken, Document, ErrorKind, GatewayError, Result,
    agent::AsideRequest,
    event::{Audience, EventSink},
    message::RequestContext,
    model::{CachePart, ContentBlock, ModelContent, ModelMessage},
    provider::{CacheObservation, ModelFrame, ModelLease, ModelRequest, ProviderFrame, Usage},
};

use super::{
    Factory,
    history::{compute, event, object},
    stream::transport_retry_fields,
};

const MAX_ASIDES: usize = 64;
const MAX_QUESTION_BYTES: usize = 16 * 1024 * 1024;
const BTW: &str = "btw";

/// Process-local counters for the BASE `btw`, `dream` and `other` metric labels.
#[derive(Default)]
pub struct Metrics {
    btw: Counters,
    dream: Counters,
    other: Counters,
}

#[derive(Default)]
struct Counters {
    started: AtomicU64,
    success: AtomicU64,
    error: AtomicU64,
    cancelled: AtomicU64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Counts {
    pub started: u64,
    pub success: u64,
    pub error: u64,
    pub cancelled: u64,
}

impl Metrics {
    pub fn snapshot(&self, purpose: &str) -> Counts {
        let counters = self.counters(purpose);
        Counts {
            started: counters.started.load(Ordering::Relaxed),
            success: counters.success.load(Ordering::Relaxed),
            error: counters.error.load(Ordering::Relaxed),
            cancelled: counters.cancelled.load(Ordering::Relaxed),
        }
    }

    fn counters(&self, purpose: &str) -> &Counters {
        match purpose {
            BTW => &self.btw,
            "dream" => &self.dream,
            _ => &self.other,
        }
    }
}

#[derive(Default)]
pub(super) struct Admission(Mutex<HashMap<String, Vec<String>>>);

struct Reservation {
    admission: Arc<Admission>,
    context: Arc<RequestContext>,
}

impl Admission {
    fn reserve(self: &Arc<Self>, context: Arc<RequestContext>) -> Result<Reservation> {
        let mut active = self.0.lock().expect("aside admission lock");
        if active
            .get(&context.session_id)
            .is_some_and(|ids| ids.contains(&context.request_id))
        {
            return Err(invalid("request_id already in flight for an aside"));
        }
        if active.values().map(Vec::len).sum::<usize>() >= MAX_ASIDES {
            return Err(GatewayError::new(
                ErrorKind::Overloaded,
                "aside admission is full",
            ));
        }
        active
            .entry(context.session_id.clone())
            .or_default()
            .push(context.request_id.clone());
        Ok(Reservation {
            admission: self.clone(),
            context,
        })
    }
}

impl Drop for Reservation {
    fn drop(&mut self) {
        let mut active = self.admission.0.lock().expect("aside admission lock");
        let ids = active
            .get_mut(&self.context.session_id)
            .expect("registered aside");
        ids.retain(|id| id != &self.context.request_id);
        if ids.is_empty() {
            active.remove(&self.context.session_id);
        }
    }
}

struct Events {
    context: Arc<RequestContext>,
    sink: Arc<dyn EventSink>,
    purpose: String,
    metrics: Arc<Metrics>,
    terminal: bool,
    publication_failed: bool,
}

impl Events {
    fn publish(&self, kind: &str, mut fields: Document) -> Result<()> {
        if kind.starts_with("aside_") {
            fields.insert("purpose".into(), json!(self.purpose));
        }
        self.sink
            .publish(Audience::Session, event(&self.context, kind, fields))
    }

    fn emit(&mut self, kind: &str, fields: Document) {
        if let Err(error) = self.publish(kind, fields)
            && (!self.publication_failed || self.terminal)
        {
            tracing::warn!(kind, error_kind = ?error.kind, "aside event publication failed");
            self.publication_failed = true;
        }
    }

    fn done(&mut self, fields: Document) -> Result<()> {
        self.terminal = true;
        let counters = self.metrics.counters(&self.purpose);
        match self.publish("aside_done", fields) {
            Ok(()) => {
                counters.success.fetch_add(1, Ordering::Relaxed);
                Ok(())
            }
            Err(error) => {
                counters.error.fetch_add(1, Ordering::Relaxed);
                tracing::warn!(error_kind = ?error.kind, "aside terminal event publication failed");
                Err(GatewayError::new(
                    error.kind,
                    "aside terminal event could not be published",
                ))
            }
        }
    }

    fn failed(&mut self, error: GatewayError) -> GatewayError {
        self.terminal = true;
        let counters = self.metrics.counters(&self.purpose);
        let error = if error.kind == ErrorKind::Cancelled {
            counters.cancelled.fetch_add(1, Ordering::Relaxed);
            interrupted()
        } else {
            counters.error.fetch_add(1, Ordering::Relaxed);
            error
        };
        self.emit("aside_failed", object(json!({"message": error.detail})));
        if error.kind == ErrorKind::Cancelled {
            error
        } else {
            GatewayError::new(
                ErrorKind::Internal,
                format!("aside failed: {}", error.detail),
            )
        }
    }
}

impl Drop for Events {
    fn drop(&mut self) {
        if !self.terminal {
            self.failed(interrupted());
        }
    }
}

pub(super) async fn run(
    factory: &Factory,
    input: AsideRequest,
    cancel: CancellationToken,
) -> Result<Document> {
    let AsideRequest {
        context,
        question,
        purpose,
        snapshot,
        files,
        events,
    } = input;
    let purpose = purpose.unwrap_or_else(|| BTW.into());
    let question = question.trim_matches(python_space);
    if question.is_empty() {
        return Err(invalid("aside question must not be empty"));
    }
    if question.len() > MAX_QUESTION_BYTES {
        return Err(GatewayError::new(
            ErrorKind::Overloaded,
            "aside question exceeds its byte limit",
        ));
    }
    if !valid_id(&context.request_id) {
        return Err(invalid(
            "request_id must be 1–64 ASCII letters, digits, underscores or hyphens",
        ));
    }
    let context = Arc::new(context);
    let reservation = factory.asides.reserve(context.clone())?;
    let mut events = Events {
        context: context.clone(),
        sink: events,
        purpose,
        metrics: factory.aside_metrics.clone(),
        terminal: false,
        publication_failed: false,
    };
    events
        .metrics
        .counters(&events.purpose)
        .started
        .fetch_add(1, Ordering::Relaxed);
    let token = cancel.child_token();
    let _stop_on_drop = token.clone().drop_guard();
    events.emit("aside_started", Document::new());
    let started = Instant::now();
    let lease = factory
        .deps
        .provider
        .clone()
        .prepare_model(&snapshot.model, &token)
        .await
        .map_err(|error| events.failed(error))?;
    let provider = lease.model().provider_name.clone();
    let model = lease.model().model_name.clone();
    let request = ModelRequest {
        snapshot: snapshot.prefix,
        tail: Some(ModelMessage {
            uuid: None,
            content: ModelContent::User {
                text: tail(&events.purpose, question),
                media: Vec::new(),
                origin_session_id: None,
            },
        }),
        model: lease.model().clone(),
        session_id: Some(context.session_id.clone()),
        media: Some(files),
        thinking: snapshot.thinking,
        reasoning_effort: snapshot.reasoning_effort,
        stream: true,
        cache_probe: true,
    };
    let generation = generate(lease.as_ref(), request, &token, &mut events)
        .await
        .map_err(|error| events.failed(error))?;
    let duration = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    let factory = factory.clone();
    let attribution = Attribution {
        model,
        provider,
        duration,
    };
    // Once the provider has settled, dropping the response receiver cannot discard the answer.
    tokio::spawn(async move {
        let _reservation = reservation;
        finish(&factory, events, generation, attribution, &token).await
    })
    .await
    .map_err(|_| GatewayError::new(ErrorKind::Internal, "aside finalizer failed"))?
}

struct Attribution {
    model: String,
    provider: String,
    duration: u64,
}

async fn finish(
    factory: &Factory,
    mut events: Events,
    generation: Generation,
    attribution: Attribution,
    cancel: &CancellationToken,
) -> Result<Document> {
    let Attribution {
        model,
        provider,
        duration,
    } = attribution;
    let usage = generation.usage;
    let request_id = events.context.request_id.clone();
    let event_model = model.clone();
    let display_usage = usage.clone();
    let output = compute(&factory.workers, &CancellationToken::new(), move || {
        render(
            generation.blocks,
            display_usage,
            request_id,
            event_model,
            duration,
        )
    })
    .await;
    let (mut response, mut done) = output.map_err(|error| events.failed(error))?;
    if !generation.parts.is_empty()
        && (usage.prompt_tokens != 0 || usage.completion_tokens != 0)
        && !cancel.is_cancelled()
    {
        let observation = CacheObservation {
            session_id: events.context.session_id.clone(),
            parts: generation.parts,
            purpose: format!("aside:{}", events.purpose),
            model,
            provider,
            prompt_tokens: usage.prompt_tokens,
            cached_tokens: usage.cached_tokens,
            advance_head: false,
        };
        match factory.deps.cache.record(observation, cancel).await {
            Ok(Some(mut record)) => {
                if let Some(expected) = record.shift_remove("expected") {
                    done.insert("cache_expected_tokens".into(), expected.clone());
                    response.insert("cache_expected_tokens".into(), expected);
                }
                if let Some(verdict @ Value::String(_)) = record.shift_remove("verdict") {
                    done.insert("cache_verdict".into(), verdict.clone());
                    response.insert("cache_verdict".into(), verdict);
                }
            }
            Ok(None) => {}
            Err(error) if error.kind == ErrorKind::Cancelled && cancel.is_cancelled() => {}
            Err(error) => {
                tracing::warn!(kind = ?error.kind, "aside cache observation could not be recorded");
                events.emit("notice", object(json!({
                    "level":"warning", "message":"Aside cache observation could not be recorded."
                })));
            }
        }
    }
    events.done(done)?;
    Ok(response)
}

struct Generation {
    blocks: Vec<ContentBlock>,
    usage: Usage,
    parts: Vec<CachePart>,
}

async fn generate(
    lease: &dyn ModelLease,
    request: ModelRequest,
    cancel: &CancellationToken,
    events: &mut Events,
) -> Result<Generation> {
    let mut call = tokio::select! {
        biased;
        () = cancel.cancelled() => return Err(interrupted()),
        call = lease.generate_observed(request, Some(events.context.request_id.clone()), cancel.clone()) => call?,
    };
    let mut latest = Usage::default();
    let mut stop_reason = None;
    let mut completed = None;
    while let Some(next) = call.frames.next().await {
        let frame = match next {
            Err(error) if error.kind == ErrorKind::Cancelled && completed.is_some() => break,
            Err(error) => return Err(error),
            Ok(ProviderFrame::Retry(delivery)) => {
                if cancel.is_cancelled() {
                    return Err(interrupted());
                }
                events.publish("notice", transport_retry_fields(&delivery.notice))?;
                delivery.acknowledge();
                continue;
            }
            Ok(ProviderFrame::Model(frame)) => frame,
        };
        match frame {
            ModelFrame::AttemptStarted(_) => {
                latest = Usage::default();
                stop_reason = None;
                completed = None;
            }
            ModelFrame::Text(text) | ModelFrame::Reasoning(text)
                if text.is_empty() || cancel.is_cancelled() => {}
            ModelFrame::Text(text) => events.emit(
                "aside_delta",
                object(json!({"kind":"text", "content":text})),
            ),
            ModelFrame::Reasoning(text) => events.emit(
                "aside_delta",
                object(json!({"kind":"reasoning", "content":text})),
            ),
            ModelFrame::Usage(usage) => update_usage(&mut latest, &mut stop_reason, usage),
            ModelFrame::Completed {
                blocks,
                usage,
                cache_parts,
                ..
            } => {
                update_usage(&mut latest, &mut stop_reason, usage);
                completed = Some((blocks, cache_parts));
            }
            ModelFrame::ToolDelta(_) => {}
        }
    }
    let (blocks, parts) = completed.ok_or_else(|| {
        if cancel.is_cancelled() {
            interrupted()
        } else {
            GatewayError::new(
                ErrorKind::Internal,
                "provider did not emit authoritative content_blocks",
            )
        }
    })?;
    latest.stop_reason = stop_reason;
    Ok(Generation {
        blocks,
        usage: latest,
        parts,
    })
}

fn update_usage(latest: &mut Usage, stop_reason: &mut Option<String>, mut usage: Usage) {
    if let Some(reason) = usage.stop_reason.take() {
        *stop_reason = Some(reason);
    }
    if usage.prompt_tokens != 0 || usage.completion_tokens != 0 || usage.cached_tokens != 0 {
        *latest = usage;
    }
}

fn render(
    blocks: Vec<ContentBlock>,
    usage: Usage,
    request_id: String,
    model: String,
    duration: u64,
) -> Result<(Document, Document)> {
    let mut content = String::new();
    let mut reasoning = String::new();
    let mut tools = Vec::new();
    for block in blocks {
        match block {
            ContentBlock::Text(text) => content.push_str(&text),
            ContentBlock::Thinking {
                text,
                redacted: false,
                ..
            } => reasoning.push_str(&text),
            ContentBlock::Thinking { .. } => {}
            ContentBlock::ToolUse(call) => tools.push(call.name),
        }
    }
    if content.trim_matches(python_space).is_empty() {
        let detail = if tools.is_empty() {
            "model returned no text".to_owned()
        } else {
            format!(
                "model returned no text; it attempted tool calls ({}) which aside never executes",
                tools.join(", ")
            )
        };
        return Err(GatewayError::new(ErrorKind::Internal, detail));
    }
    let counts = object(json!({
        "prompt_tokens": usage.prompt_tokens,
        "completion_tokens": usage.completion_tokens,
        "cached_tokens": usage.cached_tokens,
    }));
    let common = object(json!({
        "content": content, "stop_reason": usage.stop_reason, "tools_ignored": tools,
        "cache_expected_tokens": null, "cache_verdict": "", "duration_ms": duration,
    }));
    let mut done = common.clone();
    done.extend(counts.clone());
    done.insert("model".into(), json!(model));
    if !reasoning.is_empty() {
        done.insert("reasoning_content".into(), json!(reasoning));
    }
    let mut response = common;
    response.extend(object(
        json!({"ok": true, "request_id": request_id, "usage": counts}),
    ));
    Ok((response, done))
}

fn tail(purpose: &str, question: &str) -> String {
    if purpose != BTW {
        return question.to_owned();
    }
    format!(
        "## This is a side question. It is NOT part of the main task and must not change it.\n\
        ## Answer directly from the conversation above. Do NOT call any tools.\n\
        ## The tool definitions in this request are visible only because the request shares\n\
        ## the main conversation's prompt prefix (prompt cache); they are disabled.\n\
        ## Any tool call you emit is ignored.\n\n<aside-question>\n{question}\n</aside-question>"
    )
}

fn python_space(ch: char) -> bool {
    ch.is_whitespace() || matches!(ch, '\u{1c}'..='\u{1f}')
}

fn valid_id(id: &str) -> bool {
    (1..=64).contains(&id.len())
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
}

fn invalid(detail: &str) -> GatewayError {
    GatewayError::new(ErrorKind::InvalidInput, detail)
}

fn interrupted() -> GatewayError {
    GatewayError::new(ErrorKind::Cancelled, "interrupted")
}
