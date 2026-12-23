use std::{sync::Arc, time::Duration};

use axum::{
    Json, Router,
    body::Body,
    extract::{RawQuery, Request, State},
    http::{StatusCode, header},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use bytes::{Bytes, BytesMut};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

use crate::boundary::{
    CancellationToken, ErrorKind, GatewayError,
    config::ConfigSource,
    model::ToolDefinition,
    session::{SessionAccess, SessionResources},
};

use super::{
    Host, media,
    remote::{MAX_TOOLS, reference},
    workspace,
};

const MAX_REGISTRATION_BYTES: usize = 256 * 1024;
const UPLOAD_SLOTS: usize = 4;
const MEDIA_READ_SLOTS: usize = 8;
const WORK_SLOTS: usize = 8;
const BODY_DEADLINE: Duration = Duration::from_secs(90);
const MAX_UPLOAD_BYTES: u64 = 256 * 1024 * 1024;

/// Mount behind S0's authentication and role middleware, including the raw-media query-key policy.
pub fn routes(
    host: Arc<Host>,
    builtins: Arc<[ToolDefinition]>,
    sessions: Arc<dyn SessionAccess>,
    config: Arc<dyn ConfigSource>,
) -> Router {
    let state = RouteState {
        host,
        builtins,
        sessions,
        config,
        uploads: Arc::new(Semaphore::new(UPLOAD_SLOTS)),
        media_reads: Arc::new(Semaphore::new(MEDIA_READ_SLOTS)),
        blocking: Arc::new(Semaphore::new(WORK_SLOTS)),
        workspace_reads: Arc::new(Semaphore::new(64)),
        workspace_read_io: Arc::new(Semaphore::new(8)),
    };
    Router::new()
        .route("/api/tools/register", post(register))
        .route("/api/tools", get(list_tools).head(method_not_allowed))
        .route("/api/session/files", post(upload_file))
        .route(
            "/api/session/media",
            get(read_media).post(upload_media).head(method_not_allowed),
        )
        .route(
            "/api/workspace/roots",
            get(workspace::roots).head(method_not_allowed),
        )
        .route(
            "/api/workspace/list",
            get(workspace::list).head(method_not_allowed),
        )
        .route(
            "/api/workspace/stat",
            get(workspace::stat).head(method_not_allowed),
        )
        .route("/api/workspace/read", get(workspace::read))
        .method_not_allowed_fallback(method_not_allowed)
        .with_state(state)
}

async fn method_not_allowed() -> RouteError {
    RouteError::new(StatusCode::METHOD_NOT_ALLOWED, "Method Not Allowed")
}

#[derive(Clone)]
pub(super) struct RouteState {
    pub(super) host: Arc<Host>,
    builtins: Arc<[ToolDefinition]>,
    sessions: Arc<dyn SessionAccess>,
    config: Arc<dyn ConfigSource>,
    uploads: Arc<Semaphore>,
    media_reads: Arc<Semaphore>,
    blocking: Arc<Semaphore>,
    pub workspace_reads: Arc<Semaphore>,
    pub workspace_read_io: Arc<Semaphore>,
}

pub(super) type HttpResult<T> = Result<T, RouteError>;

#[derive(Debug)]
pub(super) struct RouteError {
    status: StatusCode,
    code: &'static str,
    detail: String,
}

impl RouteError {
    pub fn new(status: StatusCode, detail: impl Into<String>) -> Self {
        let code = match status {
            StatusCode::BAD_REQUEST => "bad_request",
            StatusCode::FORBIDDEN => "forbidden",
            StatusCode::NOT_FOUND => "not_found",
            StatusCode::METHOD_NOT_ALLOWED => "method_not_allowed",
            StatusCode::UNPROCESSABLE_ENTITY => "validation_error",
            StatusCode::SERVICE_UNAVAILABLE => "service_unavailable",
            StatusCode::GATEWAY_TIMEOUT => "gateway_timeout",
            StatusCode::INTERNAL_SERVER_ERROR => "internal_error",
            _ => "error",
        };
        Self {
            status,
            code,
            detail: detail.into(),
        }
    }

    pub fn bad(detail: impl Into<String>) -> Self {
        Self::new(StatusCode::BAD_REQUEST, detail)
    }
    pub fn validation(detail: impl Into<String>) -> Self {
        Self::new(StatusCode::UNPROCESSABLE_ENTITY, detail)
    }
    pub fn missing(detail: impl Into<String>) -> Self {
        Self::new(StatusCode::NOT_FOUND, detail)
    }

    fn session(err: GatewayError) -> Self {
        if matches!(err.kind, ErrorKind::NotFound | ErrorKind::InvalidInput) {
            Self::missing("session not found")
        } else {
            err.into()
        }
    }
}

impl From<GatewayError> for RouteError {
    fn from(err: GatewayError) -> Self {
        let status = match err.kind {
            ErrorKind::InvalidInput => StatusCode::BAD_REQUEST,
            ErrorKind::NotFound | ErrorKind::SessionArchived => StatusCode::NOT_FOUND,
            ErrorKind::Forbidden => StatusCode::FORBIDDEN,
            ErrorKind::Conflict => StatusCode::CONFLICT,
            ErrorKind::TimedOut => StatusCode::GATEWAY_TIMEOUT,
            ErrorKind::Overloaded | ErrorKind::Unavailable | ErrorKind::Cancelled => {
                StatusCode::SERVICE_UNAVAILABLE
            }
            _ => StatusCode::INTERNAL_SERVER_ERROR,
        };
        if status == StatusCode::INTERNAL_SERVER_ERROR {
            tracing::error!(error = %err, "tool host route failed");
            return Self::new(status, "Internal Server Error");
        }
        let mut error = Self::new(status, err.detail);
        if err.kind == ErrorKind::SessionArchived {
            error.code = "session_archived";
        }
        error
    }
}

impl IntoResponse for RouteError {
    fn into_response(self) -> Response {
        (
            self.status,
            Json(json!({"error": self.code, "detail": self.detail})),
        )
            .into_response()
    }
}

pub(super) fn permit(slots: &Arc<Semaphore>, area: &str) -> HttpResult<OwnedSemaphorePermit> {
    slots.clone().try_acquire_owned().map_err(|_| {
        RouteError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            format!("{area} capacity exhausted"),
        )
    })
}

impl RouteState {
    pub async fn blocking<T: Send + 'static>(
        &self,
        job: impl FnOnce() -> HttpResult<T> + Send + 'static,
    ) -> HttpResult<T> {
        let permit = permit(&self.blocking, "tool I/O")?;
        self.host
            .spawn_io(move || {
                let _permit = permit;
                job()
            })
            .map_err(|error| RouteError::new(StatusCode::SERVICE_UNAVAILABLE, error.detail))?
            .await
            .map_err(|err| {
                tracing::error!(error = %err, "tool I/O job failed");
                RouteError::new(StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error")
            })?
    }
}

pub(super) fn query_value(query: &RawQuery, name: &str) -> Option<String> {
    url::form_urlencoded::parse(query.0.as_deref()?.as_bytes())
        .filter(|(key, _)| key == name)
        .last()
        .map(|(_, value)| value.into_owned())
}

pub(super) fn required_query(query: &RawQuery, name: &str) -> HttpResult<String> {
    query_value(query, name).ok_or_else(|| RouteError::validation("Field required"))
}

// Match Python's choice of quoting for the names echoed by BASE.
pub(in crate::tools) fn quoted(name: &str) -> String {
    let quote = if name.contains('\'') && !name.contains('"') {
        '"'
    } else {
        '\''
    };
    let mut repr = String::from(quote);
    for ch in name.chars() {
        match ch {
            '\\' => repr.push_str("\\\\"),
            '\n' => repr.push_str("\\n"),
            '\r' => repr.push_str("\\r"),
            '\t' => repr.push_str("\\t"),
            ch if ch == quote => {
                repr.push('\\');
                repr.push(ch);
            }
            ch if ch.is_ascii_control() => repr.push_str(&format!("\\x{:02x}", ch as u32)),
            ch => repr.push(ch),
        }
    }
    repr.push(quote);
    repr
}

async fn register(State(state): State<RouteState>, request: Request) -> HttpResult<Json<Value>> {
    let client_id = request.headers().get("x-client-id").map(|value| {
        value
            .as_bytes()
            .iter()
            .copied()
            .map(char::from)
            .collect::<String>()
    });
    let generation = client_id
        .as_deref()
        .and_then(|id| state.host.registration_generation(id));
    let _permit = permit(&state.uploads, "tool registration")?;
    let json_content = request
        .headers()
        .get(header::CONTENT_TYPE)
        .is_none_or(|value| {
            value.to_str().ok().is_some_and(|mime| {
                let essence = mime
                    .split(';')
                    .next()
                    .unwrap_or_default()
                    .trim()
                    .to_ascii_lowercase();
                essence
                    .strip_prefix("application/")
                    .is_some_and(|sub| sub == "json" || sub.ends_with("+json"))
            })
        });
    let body = read_body(request, MAX_REGISTRATION_BYTES as u64, |_| {
        RouteError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "tool registration payload limit exceeded",
        )
    })
    .await?;
    let payload_bytes = body.len();
    let (client_id, definitions) = state
        .blocking(move || parse_definitions(client_id, body, json_content))
        .await?;
    let generation = generation.ok_or_else(|| {
        RouteError::bad(format!(
            "client '{client_id}' has no active WebSocket connection"
        ))
    })?;
    let registered = state
        .host
        .register(&client_id, generation, definitions, payload_bytes)?;
    Ok(Json(json!({"ok": true, "registered": registered})))
}

fn parse_definitions(
    client_id: Option<String>,
    body: Bytes,
    json_content: bool,
) -> HttpResult<(String, Vec<ToolDefinition>)> {
    let decoded: Option<Value> = if !body.is_empty() && json_content {
        Some(
            serde_json::from_slice(&body)
                .map_err(|_| RouteError::validation("JSON decode error"))?,
        )
    } else {
        None
    };
    let client_id = client_id.ok_or_else(|| RouteError::bad("missing X-Client-Id header"))?;
    if body.is_empty() {
        return Err(RouteError::validation("Field required"));
    }
    let body = decoded.ok_or_else(|| {
        RouteError::validation(
            "Input should be a valid dictionary or object to extract fields from",
        )
    })?;
    let specs = object(&body)?
        .get("tools")
        .ok_or_else(|| RouteError::validation("Field required"))?
        .as_array()
        .ok_or_else(|| RouteError::validation("Input should be a valid list"))?;
    if specs.len() > MAX_TOOLS {
        return Err(RouteError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "tool host registration limit reached",
        ));
    }
    let mut errors = Validation::default();
    let definitions = specs
        .iter()
        .filter_map(|spec| parse_definition(&client_id, spec, &mut errors))
        .collect();
    errors.finish()?;
    Ok((client_id, definitions))
}

#[derive(Default)]
struct Validation(Vec<String>);

impl Validation {
    fn record<T>(&mut self, field: HttpResult<T>) -> Option<T> {
        match field {
            Ok(value) => Some(value),
            Err(error) => {
                self.0.push(error.detail);
                None
            }
        }
    }

    fn finish(self) -> HttpResult<()> {
        if self.0.is_empty() {
            Ok(())
        } else {
            Err(RouteError::validation(self.0.join("; ")))
        }
    }
}

fn object(value: &Value) -> HttpResult<&crate::boundary::Document> {
    value.as_object().ok_or_else(|| {
        RouteError::validation(
            "Input should be a valid dictionary or object to extract fields from",
        )
    })
}

fn text(value: Option<&Value>, default: Option<&str>) -> HttpResult<String> {
    match value {
        Some(value) => value
            .as_str()
            .map(str::to_owned)
            .ok_or_else(|| RouteError::validation("Input should be a valid string")),
        None => default
            .map(str::to_owned)
            .ok_or_else(|| RouteError::validation("Field required")),
    }
}

fn provider_name(name: &str) -> bool {
    (1..=64).contains(&name.len())
        && name
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-'))
}

fn parse_definition(
    namespace: &str,
    value: &Value,
    errors: &mut Validation,
) -> Option<ToolDefinition> {
    let spec = errors.record(object(value))?;
    let error_count = errors.0.len();
    let name = errors.record(text(spec.get("name"), None).and_then(|name| {
        let invalid = |msg| RouteError::validation(format!("Value error, {msg}"));
        if name.trim().is_empty() {
            return Err(invalid("tool name must not be empty"));
        }
        if name.trim() != name {
            return Err(invalid(
                "tool name must not have leading/trailing whitespace",
            ));
        }
        if name.contains('.') {
            return Err(invalid("tool name must not contain '.'"));
        }
        Ok(name)
    }));
    let description = errors.record(text(spec.get("description"), Some("")));
    let llm_name = errors.record(
        spec.get("llm_name")
            .filter(|name| !name.is_null())
            .map(|name| {
                let name = text(Some(name), None)?;
                if !provider_name(&name) {
                    return Err(RouteError::validation(concat!(
                        "Value error, llm_name must match ",
                        "^[a-zA-Z0-9_-]{1,64}$ (provider function-name grammar)"
                    )));
                }
                Ok(name)
            })
            .transpose(),
    );
    let mut params = Vec::new();
    if let Some(input) = spec.get("params")
        && let Some(items) = errors.record(
            input
                .as_array()
                .ok_or_else(|| RouteError::validation("Input should be a valid list")),
        )
    {
        params.extend(items.iter().filter_map(|param| parse_param(param, errors)));
    }
    if errors.0.len() != error_count {
        return None;
    }
    let (name, description, llm_name) = (name?, description?, llm_name?);
    if !provider_name(llm_name.as_deref().unwrap_or(&name)) {
        return errors.record(Err(RouteError::validation(concat!(
            "Value error, effective LLM-visible name ",
            "(llm_name or name) must match ^[a-zA-Z0-9_-]{1,64}$ (provider function-name grammar)"
        ))));
    }
    Some(ToolDefinition {
        name,
        namespace: namespace.into(),
        llm_name,
        description,
        params,
        strict_args: false,
    })
}

fn schema_type(value: &str) -> bool {
    matches!(
        value,
        "string" | "integer" | "number" | "boolean" | "array" | "object"
    )
}

fn parse_param(value: &Value, errors: &mut Validation) -> Option<crate::boundary::Document> {
    let param = errors.record(object(value))?;
    let error_count = errors.0.len();
    let name = errors.record(text(param.get("name"), None));
    let types = "Input should be 'string', 'integer', 'number', 'boolean', 'array' or 'object'";
    let kind = errors.record(
        param
            .get("type")
            .ok_or_else(|| RouteError::validation("Field required"))
            .and_then(|kind| {
                if kind.as_str().is_some_and(schema_type) {
                    Ok(kind)
                } else {
                    Err(RouteError::validation(types))
                }
            }),
    );
    let description = errors.record(text(param.get("description"), Some("")));
    let default = param.get("default").cloned().unwrap_or(Value::Null);
    let required = errors.record(parse_required(
        param.get("required").unwrap_or(&Value::Null),
    ));
    let choices = param.get("enum").cloned().unwrap_or(Value::Null);
    if let Some(items) = choices.as_array() {
        for choice in items {
            errors.record(text(Some(choice), None));
        }
    } else if !choices.is_null() {
        errors.0.push("Input should be a valid list".into());
    }
    let items = param.get("items").cloned().unwrap_or(Value::Null);
    if !(items.is_null() || items.is_object() || items.as_str().is_some_and(schema_type)) {
        errors
            .0
            .push(format!("Input should be a valid dictionary; {types}"));
    }
    if errors.0.len() != error_count {
        return None;
    }
    Some(crate::boundary::Document::from_iter([
        ("name".into(), json!(name?)),
        ("type".into(), kind?.clone()),
        ("description".into(), json!(description?)),
        ("default".into(), default),
        ("required".into(), required?),
        ("enum".into(), choices),
        ("items".into(), items),
    ]))
}

fn parse_required(value: &Value) -> HttpResult<Value> {
    if value.is_null() || value.is_boolean() {
        return Ok(value.clone());
    }
    let normalized = value.as_str().map(str::to_ascii_lowercase);
    match (value.as_f64(), normalized.as_deref()) {
        (Some(0.0), _) | (_, Some("0" | "off" | "f" | "false" | "n" | "no")) => Ok(json!(false)),
        (Some(1.0), _) | (_, Some("1" | "on" | "t" | "true" | "y" | "yes")) => Ok(json!(true)),
        (number, text) if text.is_some() || number.is_some_and(|x| x.fract() == 0.0) => Err(
            RouteError::validation("Input should be a valid boolean, unable to interpret input"),
        ),
        _ => Err(RouteError::validation("Input should be a valid boolean")),
    }
}

async fn list_tools(State(state): State<RouteState>) -> HttpResult<Response> {
    let work = state.clone();
    state
        .blocking(move || {
            let remote = work.host.definition_handles();
            let mut tools: Vec<_> = work
                .builtins
                .iter()
                .chain(remote.iter().map(AsRef::as_ref))
                .collect();
            tools.sort_unstable_by(|a, b| (&a.namespace, &a.name).cmp(&(&b.namespace, &b.name)));
            let infos: Vec<_> = tools
                .into_iter()
                .map(|tool| {
                    json!({
                        "ref": reference(tool), "namespace": tool.namespace, "name": tool.name,
                        "llm_name": tool.effective_llm_name(), "description": tool.description,
                    })
                })
                .collect();
            Ok(Json(json!({"tools": infos})).into_response())
        })
        .await
}

async fn read_body(
    request: Request,
    max: u64,
    too_large: impl Fn(u64) -> RouteError,
) -> HttpResult<Bytes> {
    let declared = request
        .headers()
        .get(header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.trim().parse::<u64>().ok());
    if let Some(declared) = declared.filter(|&size| size > max) {
        return Err(too_large(declared));
    }
    if declared.is_some_and(|size| size > MAX_UPLOAD_BYTES) {
        return Err(upload_capacity());
    }
    let mut body = request.into_body();
    tokio::time::timeout(BODY_DEADLINE, async {
        let mut content = BytesMut::new();
        while let Some(frame) = body.frame().await {
            let frame = frame.map_err(|_| RouteError::bad("cannot read request body"))?;
            if let Ok(bytes) = frame.into_data() {
                let len = content.len().saturating_add(bytes.len()) as u64;
                if len > max {
                    return Err(too_large(len));
                }
                if len > MAX_UPLOAD_BYTES {
                    return Err(upload_capacity());
                }
                content.extend_from_slice(&bytes);
            }
        }
        Ok(content.freeze())
    })
    .await
    .map_err(|_| RouteError::new(StatusCode::GATEWAY_TIMEOUT, "request body timed out"))?
}

fn upload_capacity() -> RouteError {
    RouteError::new(
        StatusCode::SERVICE_UNAVAILABLE,
        "upload exceeds gateway buffer capacity",
    )
}

fn upload_config(
    config: &dyn ConfigSource,
    group: &str,
    key: &str,
    default: u64,
) -> HttpResult<u64> {
    let snapshot = config.snapshot()?;
    Ok(setting(snapshot.effective(), group, key, default))
}

fn setting(config: &crate::boundary::Document, group: &str, key: &str, default: u64) -> u64 {
    config
        .get(group)
        .and_then(|values| values.get(key))
        .and_then(Value::as_u64)
        .unwrap_or(default)
}

fn file_name(name: Option<String>) -> HttpResult<String> {
    let name =
        name.ok_or_else(|| RouteError::bad("file name is required: pass ?name=<basename>"))?;
    if name.is_empty()
        || name.len() > 128
        || name.starts_with('.')
        || name.contains(['/', '\\'])
        || name.contains("..")
        || name.bytes().any(|byte| byte.is_ascii_control())
    {
        return Err(RouteError::bad(format!(
            concat!(
                "invalid file name: {} ",
                "(expect non-empty UTF-8 encodable name, ≤ 128 bytes, no path separator / '..' / control char / leading '.')"
            ),
            quoted(&name)
        )));
    }
    Ok(name)
}

fn size_text(bytes: u64) -> String {
    if bytes < 1024 {
        return format!("{bytes} bytes");
    }
    let kb = bytes as f64 / 1024.0;
    if (kb * 10.0).round_ties_even() < 10240.0 {
        return format!("{kb:.1} KB");
    }
    format!("{:.1} MB", kb / 1024.0)
}

fn size_error(size: u64, limit: u64, thing: &str, group: &str) -> RouteError {
    RouteError::bad(format!(
        "{thing} too large: {} exceeds the {} per-{thing} limit (config {group}.max_bytes)",
        size_text(size),
        size_text(limit)
    ))
}

async fn resources(
    state: &RouteState,
    session_id: &str,
    cancel: &CancellationToken,
) -> HttpResult<SessionResources> {
    state
        .sessions
        .resources(session_id, cancel)
        .await
        .map_err(RouteError::session)
}

async fn recheck_resources(
    state: &RouteState,
    session_id: &str,
    initial: &SessionResources,
    cancel: &CancellationToken,
) -> HttpResult<()> {
    let current = resources(state, session_id, cancel).await?;
    if initial.session_id != current.session_id {
        return Err(RouteError::new(
            StatusCode::CONFLICT,
            "session changed during upload",
        ));
    }
    // Keep the original generation-bound handle; a lookup after restore must not retarget the write.
    Ok(())
}

fn upload_write_error(err: GatewayError) -> RouteError {
    if err.kind == ErrorKind::NotFound {
        RouteError::missing("session not found")
    } else {
        err.into()
    }
}

async fn upload_file(
    State(state): State<RouteState>,
    query: RawQuery,
    request: Request,
) -> HttpResult<Json<Value>> {
    let session_id = required_query(&query, "session_id")?;
    let cancel = CancellationToken::new();
    let _cancel_on_drop = cancel.clone().drop_guard();
    let initial = resources(&state, &session_id, &cancel).await?;
    let name = file_name(query_value(&query, "name"))?;
    let _permit = permit(&state.uploads, "session upload")?;
    let limit = upload_config(&*state.config, "files", "max_bytes", 67_108_864)?;
    let data = read_body(request, limit, |size| {
        size_error(size, limit, "file", "files")
    })
    .await?;
    recheck_resources(&state, &session_id, &initial, &cancel).await?;
    if data.is_empty() {
        return Err(RouteError::bad("empty request body: expected file bytes"));
    }
    let limit = upload_config(&*state.config, "files", "max_bytes", 67_108_864)?;
    if data.len() as u64 > limit {
        return Err(size_error(data.len() as u64, limit, "file", "files"));
    }
    let file = initial
        .files
        .write_file(&name, data, &cancel)
        .await
        .map_err(upload_write_error)?;
    Ok(Json(
        json!({"ok": true, "file": {"name": file.name, "path": file.path, "bytes": file.bytes}}),
    ))
}

async fn upload_media(
    State(state): State<RouteState>,
    query: RawQuery,
    request: Request,
) -> HttpResult<Json<Value>> {
    let session_id = required_query(&query, "session_id")?;
    let name = query_value(&query, "name");
    let cancel = CancellationToken::new();
    let _cancel_on_drop = cancel.clone().drop_guard();
    let initial = resources(&state, &session_id, &cancel).await?;
    let permit = permit(&state.uploads, "session upload")?;
    let limit = upload_config(&*state.config, "images", "max_bytes", 4_718_592)?;
    let data = read_body(request, limit, |size| {
        size_error(size, limit, "image", "images")
    })
    .await?;
    recheck_resources(&state, &session_id, &initial, &cancel).await?;
    let snapshot = state.config.snapshot()?;
    let limit = setting(snapshot.effective(), "images", "max_bytes", 4_718_592);
    let edge = setting(snapshot.effective(), "images", "max_edge", 8000);
    if data.len() as u64 > limit {
        return Err(size_error(data.len() as u64, limit, "image", "images"));
    }
    let (media, data, _permit) = state
        .blocking(move || {
            let media = media::upload_ref(&data, name, edge)?;
            Ok((media, data, permit))
        })
        .await?;
    let bytes = data.len();
    initial
        .files
        .write_media(&media.id, data, &cancel)
        .await
        .map_err(upload_write_error)?;
    state.host.record_media_upload(bytes);
    Ok(Json(json!({"ok": true, "media": media})))
}

async fn read_media(State(state): State<RouteState>, query: RawQuery) -> HttpResult<Response> {
    let session_id = required_query(&query, "session_id")?;
    let id = required_query(&query, "media_id")?;
    let cancel = CancellationToken::new();
    let _cancel_on_drop = cancel.clone().drop_guard();
    let session = resources(&state, &session_id, &cancel).await?;
    if !media::valid_id(&id) {
        return Err(RouteError::missing("media not found"));
    }
    let permit = permit(&state.media_reads, "media read")?;
    let data = session
        .files
        .read(&id, &cancel)
        .await
        .map_err(upload_write_error)?
        .ok_or_else(|| RouteError::missing("media not found"))?;
    let mime = media::mime(&data).unwrap_or("application/octet-stream");
    let len = data.len();
    let task = state
        .host
        .admit()
        .map_err(|error| RouteError::new(StatusCode::SERVICE_UNAVAILABLE, error.detail))?;
    let body = Body::from_stream(async_stream::stream! {
        let (_permit, _task) = (permit, task);
        for start in (0..len).step_by(64 * 1024) {
            yield Ok::<_, std::io::Error>(data.slice(start..(start + 64 * 1024).min(len)));
        }
    });
    Ok(Response::builder()
        .header(header::CONTENT_TYPE, mime)
        .header(header::CONTENT_LENGTH, len)
        .header(header::ETAG, format!("\"{id}\""))
        .header(
            header::CACHE_CONTROL,
            "private, max-age=31536000, immutable",
        )
        .header(header::X_CONTENT_TYPE_OPTIONS, "nosniff")
        .body(body)
        .expect("valid media headers"))
}
