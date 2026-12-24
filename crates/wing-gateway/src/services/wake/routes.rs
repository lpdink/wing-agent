use std::sync::Arc;

use axum::{
    Json, Router,
    body::{Body, Bytes},
    extract::{DefaultBodyLimit, FromRequest, RawQuery, Request, State},
    http::{HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use futures_util::StreamExt;
use serde::{Deserialize, Deserializer, Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use tokio::{
    io::{AsyncSeekExt, AsyncWriteExt},
    sync::{OwnedSemaphorePermit, oneshot},
};
use tokio_util::io::ReaderStream;

use crate::boundary::{CancellationToken, ErrorKind, GatewayError, Result};

use super::{
    Control, PORT_DEADLINE, WakeService, control_error, invalid,
    spec::{Spec, local_iso, now_ms},
    store::{Kind, Registration, Trigger},
    unavailable,
};

const BODY_LIMIT: usize = 512 * 1024;
const LIST_SPOOL_LIMIT: usize = 64 * 1024 * 1024;

pub(super) fn router(wake: Arc<WakeService>) -> Router<()> {
    Router::new()
        .route("/api/wake/create", post(create))
        .route("/api/wake/list", get(list))
        .route("/api/wake/cancel", post(cancel))
        .layer(DefaultBodyLimit::max(BODY_LIMIT))
        .with_state(wake)
}

#[derive(Deserialize)]
struct CreateRequest {
    kind: Kind,
    target_session_id: String,
    source_session_id: Option<String>,
    on_events: Option<String>,
    spec: Option<String>,
    prompt: Option<String>,
    #[serde(default, deserialize_with = "optional_int")]
    times: Option<i64>,
    #[serde(default, deserialize_with = "wire_bool")]
    cycle_guard: bool,
}

#[derive(Deserialize)]
struct CancelRequest {
    #[serde(deserialize_with = "wire_int")]
    id: i64,
}

#[derive(Serialize)]
struct WakeInfo {
    id: i64,
    kind: Kind,
    target_session_id: String,
    source_session_id: Option<String>,
    on_events: String,
    spec: Option<String>,
    prompt: Option<String>,
    state: String,
    fire_count: i64,
    last_fire_at: Option<String>,
    last_error: Option<String>,
    created_at: String,
    next_fire_at: Option<String>,
}

impl TryFrom<Trigger> for WakeInfo {
    type Error = GatewayError;

    fn try_from(trigger: Trigger) -> Result<Self> {
        let stamp = |ms| {
            local_iso(ms).ok_or_else(|| unavailable("wing.db contains an invalid wake timestamp"))
        };
        Ok(Self {
            id: trigger.id,
            kind: trigger.kind,
            target_session_id: trigger.target,
            source_session_id: trigger.source,
            on_events: trigger.events,
            spec: trigger.spec,
            prompt: trigger.prompt,
            state: trigger.state,
            fire_count: trigger.count,
            last_fire_at: trigger.last_fire.map(stamp).transpose()?,
            last_error: trigger.last_error,
            created_at: stamp(trigger.created)?,
            next_fire_at: trigger.next.map(stamp).transpose()?,
        })
    }
}

#[derive(Serialize)]
struct CreateResponse {
    wake: WakeInfo,
    created: bool,
}

#[derive(Serialize)]
struct CancelResponse {
    ok: bool,
    canceled: bool,
}

async fn create(State(service): State<Arc<WakeService>>, body: Request) -> HttpResult<Response> {
    let slot = request_slot(&service)?;
    let mut request: CreateRequest =
        parse_body(&service, body, &slot, &["kind", "target_session_id"]).await?;
    let stop = CancellationToken::new();
    let _cancel = stop.clone().drop_guard();
    service.store.ready(&stop).await.map_err(db_error)?;
    request.target_session_id = request.target_session_id.trim().to_owned();
    let source = (request.kind == Kind::Session)
        .then_some(request.source_session_id.as_deref())
        .flatten()
        .map(str::trim);
    let check = service.check_create(&request.target_session_id, source)?;
    service
        .require_session(&request.target_session_id, "target_session_id", &stop)
        .await?;
    let raw_events = request.on_events.take();
    let on_events = blocking_request(&slot, move || parse_events(raw_events.as_deref())).await??;
    if request.kind == Kind::Session {
        let source = source
            .filter(|sid| !sid.is_empty())
            .ok_or_else(|| invalid("session wake requires source_session_id"))?;
        if request.spec.as_ref().is_some_and(|spec| !spec.is_empty()) {
            return Err(invalid("spec only applies to timer wakes").into());
        }
        if source == request.target_session_id {
            return Err(invalid("source_session_id and target_session_id must differ（唤醒自己会立刻再触发一轮，一律拒绝）").into());
        }
        service
            .require_session(source, "source_session_id", &stop)
            .await?;
    }
    let registration = blocking_request(&slot, move || request.registration(on_events)).await??;
    let (reply, confirmed) = oneshot::channel();
    service
        .controls
        .try_send(Control::Create {
            check,
            registration,
            cancel: stop.clone(),
            reply,
        })
        .map_err(control_error)?;
    let (trigger, created) = confirmed
        .await
        .map_err(|_| unavailable("dispatcher did not confirm registration"))?
        .map_err(db_error)?;
    encode(move || {
        let _slot = slot;
        Ok(CreateResponse {
            wake: trigger.try_into()?,
            created,
        })
    })
    .await
}

impl CreateRequest {
    fn registration(self, events: &'static str) -> Result<Registration> {
        let now = now_ms();
        let mut wake = Registration {
            kind: self.kind,
            target: self.target_session_id,
            source: None,
            events,
            spec: None,
            next: None,
            times: self.times,
            prompt: self.prompt.filter(|text| !text.trim().is_empty()),
            created: now,
            guard: self.cycle_guard,
        };
        match wake.kind {
            Kind::Session => wake.source = self.source_session_id.map(|sid| sid.trim().to_owned()),
            Kind::Timer => {
                if self.source_session_id.is_some_and(|sid| !sid.is_empty()) {
                    return Err(invalid("timer wake does not take source_session_id"));
                }
                if wake.guard {
                    return Err(invalid("cycle_guard only applies to session wakes"));
                }
                let spec = self
                    .spec
                    .as_deref()
                    .filter(|spec| !spec.trim().is_empty())
                    .ok_or_else(|| invalid("timer wake requires a spec (in/at/every/daily)"))?;
                let spec = Spec::parse(spec)?;
                if wake.prompt.is_none() {
                    return Err(invalid("timer wake requires a prompt"));
                }
                if spec.one_shot() {
                    if wake.times.is_some() {
                        return Err(invalid(format!(
                            "times only applies to recurring specs (every/daily); {} fires once",
                            spec.kind()
                        )));
                    }
                    wake.times = Some(1);
                }
                wake.next = Some(spec.schedule(now)?);
                wake.spec = Some(spec.text()?);
            }
        }
        if let Some(times) = wake.times
            && times <= 0
        {
            return Err(invalid(format!("times must be >= 1, got {times}")));
        }
        Ok(wake)
    }
}

async fn list(
    State(service): State<Arc<WakeService>>,
    RawQuery(query): RawQuery,
) -> HttpResult<Response> {
    let all = query
        .as_deref()
        .and_then(|query| {
            url::form_urlencoded::parse(query.as_bytes())
                .filter(|(key, _)| key == "all")
                .last()
        })
        .map(|(_, value)| {
            parse_bool(&value).ok_or_else(|| {
                HttpError::validation("Input should be a valid boolean, unable to interpret input")
            })
        })
        .transpose()?
        .unwrap_or(false);
    let stop = CancellationToken::new();
    let _cancel = stop.clone().drop_guard();
    wait_for_listed_writes(&service, all, &stop)
        .await
        .map_err(db_error)?;
    let _slot = request_slot(&service)?;
    let permit =
        Arc::new(service.listing.clone().try_acquire_owned().map_err(|_| {
            GatewayError::new(ErrorKind::Overloaded, "wake list capacity exceeded")
        })?);
    let first = match service.store.list_page(all, i64::MAX, &stop).await {
        Ok(page) => page,
        Err(error) if error.kind == ErrorKind::Unavailable => {
            tracing::warn!(error = ?error, "wake: list degraded because wing.db is unavailable");
            Vec::new()
        }
        Err(error) => return Err(db_error(error).into()),
    };
    if first.is_empty() {
        return Ok(Json(json!({ "wakes": [] })).into_response());
    }
    let spool = blocking_request(&permit, tempfile::tempfile)
        .await?
        .map_err(list_io)?;
    let mut file = tokio::fs::File::from_std(spool);
    file.write_all(b"{\"wakes\":[").await.map_err(list_io)?;
    let mut remaining = LIST_SPOOL_LIMIT - b"{\"wakes\":[]}".len();
    let mut page = first;
    let mut comma = false;
    while let Some(last) = page.last() {
        let next = last.id.checked_sub(1);
        let encoded = blocking_request(&permit, move || encode_page(page, comma)).await??;
        remaining = remaining.checked_sub(encoded.len()).ok_or_else(|| {
            GatewayError::new(
                ErrorKind::Overloaded,
                "wake list response exceeds spool capacity",
            )
        })?;
        file.write_all(&encoded).await.map_err(list_io)?;
        comma = true;
        let Some(upper) = next else { break };
        page = service
            .store
            .list_page(all, upper, &stop)
            .await
            .map_err(db_error)?;
    }
    file.write_all(b"]}").await.map_err(list_io)?;
    file.flush().await.map_err(list_io)?;
    let size = file.stream_position().await.map_err(list_io)?;
    file.rewind().await.map_err(list_io)?;
    let body = async_stream::stream! {
        let _permit = permit;
        let mut chunks = ReaderStream::new(file);
        while let Some(chunk) = chunks.next().await {
            if let Err(error) = &chunk {
                tracing::error!(%error, "wake: list response spool read failed");
            }
            yield chunk;
        }
    };
    let mut response = Response::new(Body::from_stream(body));
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    response
        .headers_mut()
        .insert(header::CONTENT_LENGTH, HeaderValue::from(size));
    Ok(response)
}

async fn wait_for_listed_writes(
    service: &WakeService,
    all: bool,
    cancel: &CancellationToken,
) -> Result<()> {
    // Snapshot before SQLite reads so a completed write cannot hide a stale row.
    let pending: Vec<_> = service
        .local()
        .in_flight
        .iter()
        .filter_map(|(&id, flight)| Some((id, flight.write.as_ref()?.pending()?)))
        .collect();
    if pending.is_empty() {
        return Ok(());
    }
    let ids = pending.iter().map(|(id, _)| *id).collect();
    let listed = match service.store.listed_writes(ids, all, cancel).await {
        Ok(listed) => listed,
        Err(error) if error.kind == ErrorKind::Unavailable => return Ok(()),
        Err(error) => return Err(error),
    };
    if listed.is_empty() {
        return Ok(());
    }
    let _waiter = service.list_waiters.try_acquire().map_err(|_| {
        GatewayError::new(
            ErrorKind::Overloaded,
            "wake list commit wait capacity exceeded",
        )
    })?;
    let waiting = pending
        .into_iter()
        .filter(|(id, _)| listed.contains(id))
        .map(|(_, done)| done.cancelled_owned());
    tokio::select! {
        biased;
        () = cancel.cancelled() => Err(GatewayError::new(ErrorKind::Cancelled, "wake list cancelled")),
        () = service.delivery_stop.cancelled() => Err(unavailable("wake service is stopping")),
        result = tokio::time::timeout(PORT_DEADLINE, futures_util::future::join_all(waiting)) =>
            result.map(|_| ()).map_err(|_| GatewayError::new(ErrorKind::TimedOut, "wake input accounting is still settling")),
    }
}

fn encode_page(page: Vec<Trigger>, mut comma: bool) -> Result<Vec<u8>> {
    let mut output = Vec::new();
    for trigger in page {
        if comma {
            output.push(b',');
        }
        serde_json::to_writer(&mut output, &WakeInfo::try_from(trigger)?).map_err(|error| {
            tracing::error!(%error, "wake: list serialization failed");
            unavailable("could not encode wake list")
        })?;
        comma = true;
    }
    Ok(output)
}

fn list_io(error: std::io::Error) -> GatewayError {
    tracing::error!(%error, "wake: list response spool failed");
    unavailable("could not prepare wake list")
}

async fn cancel(
    State(service): State<Arc<WakeService>>,
    body: Request,
) -> HttpResult<Json<CancelResponse>> {
    let slot = request_slot(&service)?;
    let CancelRequest { id } = parse_body(&service, body, &slot, &["id"]).await?;
    if !service.running.load(std::sync::atomic::Ordering::Acquire) {
        return Err(unavailable("dispatcher is stopped").into());
    }
    let (reply, confirmed) = oneshot::channel();
    service
        .controls
        .try_send(Control::Cancel { id, reply })
        .map_err(control_error)?;
    let canceled = confirmed
        .await
        .map_err(|_| unavailable("dispatcher did not confirm cancellation"))?
        .map_err(db_error)?;
    Ok(Json(CancelResponse { ok: true, canceled }))
}

fn parse_events(raw: Option<&str>) -> Result<&'static str> {
    let mut done = false;
    let mut ask = false;
    for event in raw.unwrap_or("done,ask").split(',').map(str::trim) {
        if event.eq_ignore_ascii_case("done") {
            done = true;
        } else if event.eq_ignore_ascii_case("ask") {
            ask = true;
        } else if !event.is_empty() {
            return Err(invalid(format!(
                "unknown on_events value '{}' (expected a comma list of: done,ask)",
                event.to_lowercase().escape_debug()
            )));
        }
    }
    match (done, ask) {
        (true, true) => Ok("done,ask"),
        (true, false) => Ok("done"),
        (false, true) => Ok("ask"),
        _ => Err(invalid(
            "on_events must not be empty (expected a comma list of: done,ask)",
        )),
    }
}

fn parse_bool(text: &str) -> Option<bool> {
    match text.to_ascii_lowercase().as_str() {
        "1" | "true" | "t" | "yes" | "y" | "on" => Some(true),
        "0" | "false" | "f" | "no" | "n" | "off" => Some(false),
        _ => None,
    }
}

fn wire_bool<'de, D: Deserializer<'de>>(de: D) -> std::result::Result<bool, D::Error> {
    let value = Value::deserialize(de)?;
    value
        .as_bool()
        .or_else(|| match value {
            Value::Number(n) if n.as_f64() == Some(0.0) => Some(false),
            Value::Number(n) if n.as_f64() == Some(1.0) => Some(true),
            Value::String(text) => parse_bool(&text),
            _ => None,
        })
        .ok_or_else(|| serde::de::Error::custom("Input should be a valid boolean"))
}

fn value_int(value: Value) -> Option<i64> {
    match value {
        Value::Bool(value) => Some(i64::from(value)),
        Value::Number(n) => n.as_i64().or_else(|| {
            let float = n.as_f64()?;
            (n.is_f64()
                && float.fract() == 0.0
                && float >= i64::MIN as f64
                && float < -(i64::MIN as f64))
                .then_some(float as i64)
        }),
        Value::String(text) => {
            let text = text.trim();
            text.parse().ok().or_else(|| {
                let (whole, fraction) = text.split_once('.')?;
                (!fraction.is_empty() && fraction.bytes().all(|ch| ch == b'0'))
                    .then_some(whole)?
                    .parse()
                    .ok()
            })
        }
        _ => None,
    }
}

fn wire_int<'de, D: Deserializer<'de>>(de: D) -> std::result::Result<i64, D::Error> {
    value_int(Value::deserialize(de)?)
        .ok_or_else(|| serde::de::Error::custom("Input should be a valid integer"))
}

fn optional_int<'de, D: Deserializer<'de>>(de: D) -> std::result::Result<Option<i64>, D::Error> {
    let value = Value::deserialize(de)?;
    if value.is_null() {
        Ok(None)
    } else {
        value_int(value)
            .map(Some)
            .ok_or_else(|| serde::de::Error::custom("Input should be a valid integer"))
    }
}

fn request_slot(service: &WakeService) -> Result<Arc<OwnedSemaphorePermit>> {
    service
        .requests
        .clone()
        .try_acquire_owned()
        .map(Arc::new)
        .map_err(|_| GatewayError::new(ErrorKind::Overloaded, "wake request capacity exceeded"))
}

async fn parse_body<T: DeserializeOwned + Send + 'static>(
    service: &Arc<WakeService>,
    body: Request,
    slot: &Arc<OwnedSemaphorePermit>,
    required: &'static [&'static str],
) -> HttpResult<T> {
    let content_type = body.headers().get(header::CONTENT_TYPE).cloned();
    let bytes = Bytes::from_request(body, service).await.map_err(|error| {
        if error.status() == StatusCode::PAYLOAD_TOO_LARGE {
            HttpError::new(
                StatusCode::PAYLOAD_TOO_LARGE,
                "payload_too_large",
                "wake request is too large",
            )
        } else {
            HttpError::validation("Error reading request body")
        }
    })?;
    if !bytes.is_empty()
        && content_type.is_some_and(|value| {
            !value.to_str().ok().is_some_and(|content_type| {
                let media = content_type
                    .split(';')
                    .next()
                    .unwrap_or_default()
                    .trim()
                    .to_ascii_lowercase();
                media == "application/json"
                    || (media.starts_with("application/") && media.ends_with("+json"))
            })
        })
    {
        return Err(HttpError::validation(
            "Input should be a valid dictionary or object to extract fields from",
        ));
    }
    blocking_request(slot, move || {
        let object: Value = serde_json::from_slice(&bytes).map_err(|error| {
            if error.is_eof() && bytes.is_empty() {
                HttpError::validation("Field required")
            } else {
                HttpError::validation("JSON decode error")
            }
        })?;
        if !object.is_object() {
            return Err(HttpError::validation(
                "Input should be a valid dictionary or object to extract fields from",
            ));
        }
        let missing = required
            .iter()
            .filter(|key| object.get(**key).is_none())
            .count();
        if missing != 0 {
            return Err(HttpError::validation(
                vec!["Field required"; missing].join("; "),
            ));
        }
        serde_json::from_value(object).map_err(|error| {
            let detail = error.to_string();
            let detail = if detail.starts_with("missing field") {
                "Field required".to_owned()
            } else if detail.starts_with("unknown variant") {
                "Input should be 'session' or 'timer'".to_owned()
            } else if detail.ends_with("expected a string") {
                "Input should be a valid string".to_owned()
            } else {
                detail
            };
            HttpError::validation(detail)
        })
    })
    .await?
}

async fn blocking_request<T: Send + 'static>(
    slot: &Arc<OwnedSemaphorePermit>,
    job: impl FnOnce() -> T + Send + 'static,
) -> HttpResult<T> {
    let slot = slot.clone();
    Ok(tokio::task::spawn_blocking(move || {
        let _slot = slot;
        job()
    })
    .await
    .map_err(worker_error)?)
}

async fn encode<T: Serialize>(
    encode: impl FnOnce() -> Result<T> + Send + 'static,
) -> HttpResult<Response> {
    Ok(
        tokio::task::spawn_blocking(move || encode().map(|value| Json(value).into_response()))
            .await
            .map_err(worker_error)??,
    )
}

fn worker_error(error: tokio::task::JoinError) -> GatewayError {
    tracing::error!(error = ?error, "wake HTTP worker failed");
    GatewayError::new(ErrorKind::Internal, "wake HTTP worker failed")
}

fn db_error(error: GatewayError) -> GatewayError {
    match error.kind {
        ErrorKind::Unavailable if error.detail.starts_with("wake unavailable:") => error,
        ErrorKind::Unavailable
        | ErrorKind::WriteUncertain
        | ErrorKind::Internal
        | ErrorKind::TimedOut => {
            tracing::warn!(error = ?error, "wake wing.db operation failed");
            unavailable("wing.db did not confirm the operation")
        }
        _ => error,
    }
}

type HttpResult<T> = std::result::Result<T, HttpError>;

struct HttpError {
    status: StatusCode,
    error: &'static str,
    detail: String,
}

impl HttpError {
    fn new(status: StatusCode, error: &'static str, detail: impl Into<String>) -> Self {
        Self {
            status,
            error,
            detail: detail.into(),
        }
    }

    fn validation(detail: impl Into<String>) -> Self {
        Self::new(StatusCode::UNPROCESSABLE_ENTITY, "validation_error", detail)
    }
}

impl From<GatewayError> for HttpError {
    fn from(error: GatewayError) -> Self {
        let (status, code) = match error.kind {
            ErrorKind::InvalidInput => (StatusCode::BAD_REQUEST, "bad_request"),
            ErrorKind::NotFound | ErrorKind::SessionArchived => {
                (StatusCode::NOT_FOUND, "not_found")
            }
            ErrorKind::Conflict => (StatusCode::CONFLICT, "wake_cycle"),
            ErrorKind::Unavailable
            | ErrorKind::Overloaded
            | ErrorKind::Cancelled
            | ErrorKind::WriteUncertain => (StatusCode::SERVICE_UNAVAILABLE, "service_unavailable"),
            ErrorKind::TimedOut => (StatusCode::GATEWAY_TIMEOUT, "gateway_timeout"),
            ErrorKind::Forbidden => (StatusCode::FORBIDDEN, "forbidden"),
            _ => (StatusCode::INTERNAL_SERVER_ERROR, "internal_error"),
        };
        Self::new(status, code, error.detail)
    }
}

impl IntoResponse for HttpError {
    fn into_response(self) -> Response {
        (
            self.status,
            Json(json!({"error": self.error, "detail": self.detail})),
        )
            .into_response()
    }
}
