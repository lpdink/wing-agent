use std::{
    collections::HashMap,
    fs::{File, OpenOptions},
    io::{self, Read, Seek},
    path::Path,
    sync::Arc,
};

use axum::{
    Json, Router,
    body::Body,
    extract::{RawQuery, Request, State},
    http::{StatusCode, header},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use bytes::{Bytes, BytesMut};
use serde_json::{Value, json, value::RawValue};
use tokio::sync::Semaphore;

use crate::boundary::{
    CancellationToken, ErrorKind, GatewayError,
    config::ConfigSource,
    model::ToolDefinition,
    session::{SessionAccess, SessionResources},
};

use super::{Host, media, remote::reference, workspace};

const UPLOAD_CHUNK: usize = 64 * 1024;

mod payload {
    include!("../builtin/image/payload.rs");
}
#[cfg(test)]
#[path = "routes/repair_tests.rs"]
mod repair_tests;

/// Mount behind S0's authentication and role middleware, including the raw-media query-key policy.
pub fn routes(
    host: Arc<Host>,
    builtins: Arc<[ToolDefinition]>,
    sessions: Arc<dyn SessionAccess>,
    config: Arc<dyn ConfigSource>,
) -> Router {
    router(route_state(host, builtins, sessions, config))
}

fn route_state(
    host: Arc<Host>,
    builtins: Arc<[ToolDefinition]>,
    sessions: Arc<dyn SessionAccess>,
    config: Arc<dyn ConfigSource>,
) -> RouteState {
    RouteState {
        host,
        builtins,
        sessions,
        config,
        workspace_io: Arc::new(Semaphore::new(40)),
    }
}

fn router(state: RouteState) -> Router {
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
    pub(super) workspace_io: Arc<Semaphore>,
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

impl RouteState {
    pub(super) async fn workspace_io<T: Send + 'static>(
        &self,
        job: impl FnOnce() -> HttpResult<T> + Send + 'static,
    ) -> HttpResult<T> {
        // Starlette sync handlers and FileResponse reads share AnyIO's 40-worker default.
        let worker = self
            .workspace_io
            .clone()
            .acquire_owned()
            .await
            .expect("workspace pool stays open");
        self.run_io(move || {
            let _worker = worker;
            job()
        })
        .await
    }

    pub(super) async fn run_io<T: Send + 'static>(
        &self,
        job: impl FnOnce() -> HttpResult<T> + Send + 'static,
    ) -> HttpResult<T> {
        let task = self.host.admit()?;
        crate::platform::blocking::spawn(task, job)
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
    let body = read_body(&state.host, request).await?;
    let (client_id, definitions) = state
        .run_io(move || parse_definitions(client_id, body, json_content))
        .await?;
    let generation = generation.ok_or_else(|| {
        RouteError::bad(format!(
            "client '{client_id}' has no active WebSocket connection"
        ))
    })?;
    let registered = state.host.register(&client_id, generation, definitions)?;
    Ok(Json(json!({"ok": true, "registered": registered})))
}

fn parse_definitions(
    client_id: Option<String>,
    body: Bytes,
    json_content: bool,
) -> HttpResult<(String, Vec<ToolDefinition>)> {
    let decoded: Option<&RawValue> = if !body.is_empty() && json_content {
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
    let fields = object(body)?;
    let specs = array(
        fields
            .get("tools")
            .copied()
            .ok_or_else(|| RouteError::validation("Field required"))?,
    )?;
    let mut errors = Validation::default();
    let definitions = specs
        .into_iter()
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

fn object(value: &RawValue) -> HttpResult<HashMap<String, &RawValue>> {
    if !value.get().starts_with('{') {
        return Err(RouteError::validation(
            "Input should be a valid dictionary or object to extract fields from",
        ));
    }
    serde_json::from_str(value.get()).map_err(|_| RouteError::validation("JSON decode error"))
}

fn array(value: &RawValue) -> HttpResult<Vec<&RawValue>> {
    serde_json::from_str(value.get())
        .map_err(|_| RouteError::validation("Input should be a valid list"))
}

fn text(value: Option<&RawValue>, default: Option<&str>) -> HttpResult<String> {
    match value {
        Some(value) => serde_json::from_str(value.get())
            .map_err(|_| RouteError::validation("Input should be a valid string")),
        None => default
            .map(str::to_owned)
            .ok_or_else(|| RouteError::validation("Field required")),
    }
}

fn schema_value(value: Option<&RawValue>) -> HttpResult<Value> {
    match value {
        Some(value) => serde_json::from_str(value.get())
            .map_err(|_| RouteError::validation("JSON decode error")),
        None => Ok(Value::Null),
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
    value: &RawValue,
    errors: &mut Validation,
) -> Option<ToolDefinition> {
    let spec = errors.record(object(value))?;
    let error_count = errors.0.len();
    let name = errors.record(text(spec.get("name").copied(), None).and_then(|name| {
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
    let description = errors.record(text(spec.get("description").copied(), Some("")));
    let llm_name = errors.record(
        spec.get("llm_name")
            .copied()
            .filter(|name| name.get() != "null")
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
        && let Some(items) = errors.record(array(input))
    {
        params.extend(
            items
                .into_iter()
                .filter_map(|param| parse_param(param, errors)),
        );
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

fn parse_param(value: &RawValue, errors: &mut Validation) -> Option<crate::boundary::Document> {
    let param = errors.record(object(value))?;
    let error_count = errors.0.len();
    let name = errors.record(text(param.get("name").copied(), None));
    let types = "Input should be 'string', 'integer', 'number', 'boolean', 'array' or 'object'";
    let kind = errors.record(match param.get("type") {
        None => Err(RouteError::validation("Field required")),
        Some(kind) => text(Some(kind), None)
            .ok()
            .filter(|kind| schema_type(kind))
            .ok_or_else(|| RouteError::validation(types)),
    });
    let description = errors.record(text(param.get("description").copied(), Some("")));
    let default = errors.record(schema_value(param.get("default").copied()));
    let required = errors.record(
        schema_value(param.get("required").copied()).and_then(|value| parse_required(&value)),
    );
    let choices = param
        .get("enum")
        .filter(|raw| raw.get() != "null")
        .and_then(|raw| {
            errors.record(array(raw)).map(|items| {
                items
                    .into_iter()
                    .filter_map(|choice| errors.record(text(Some(choice), None)))
                    .collect::<Vec<_>>()
            })
        });
    let items = errors.record(schema_value(param.get("items").copied()).and_then(|items| {
        if items.is_null() || items.is_object() || items.as_str().is_some_and(schema_type) {
            Ok(items)
        } else {
            Err(RouteError::validation(format!(
                "Input should be a valid dictionary; {types}"
            )))
        }
    }));
    if errors.0.len() != error_count {
        return None;
    }
    Some(crate::boundary::Document::from_iter([
        ("name".into(), json!(name?)),
        ("type".into(), json!(kind?)),
        ("description".into(), json!(description?)),
        ("default".into(), default?),
        ("required".into(), required?),
        ("enum".into(), json!(choices)),
        ("items".into(), items?),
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
        .run_io(move || {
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

fn declared_size(request: &Request) -> Option<u64> {
    request
        .headers()
        .get(header::CONTENT_LENGTH)?
        .to_str()
        .ok()?
        .trim()
        .parse()
        .ok()
}

async fn body_chunk(
    host: &Host,
    body: &mut axum::body::BodyDataStream,
) -> HttpResult<Option<Bytes>> {
    use futures_util::StreamExt;

    tokio::select! {
        biased;
        () = host.closing() => Err(RouteError::new(StatusCode::SERVICE_UNAVAILABLE, "tool hosts are shutting down")),
        chunk = body.next() => chunk.transpose().map_err(|_| RouteError::bad("cannot read request body")),
    }
}

async fn read_body(host: &Host, request: Request) -> HttpResult<Bytes> {
    let mut body = request.into_body().into_data_stream();
    let mut content = BytesMut::new();
    while let Some(bytes) = body_chunk(host, &mut body).await? {
        content.extend_from_slice(&bytes);
    }
    Ok(content.freeze())
}

async fn stage_upload(
    state: &RouteState,
    request: Request,
    declared: Option<u64>,
) -> HttpResult<Bytes> {
    let mut body = request.into_body().into_data_stream();
    let mut content = payload::Payload::default();
    let mut pending = BytesMut::with_capacity(UPLOAD_CHUNK);
    let mut size = 0u64;
    while let Some(bytes) = body_chunk(&state.host, &mut body).await? {
        size = size.saturating_add(bytes.len() as u64);
        for chunk in bytes.chunks(UPLOAD_CHUNK) {
            pending.extend_from_slice(chunk);
            if pending.len() >= UPLOAD_CHUNK {
                let piece = pending.split().freeze();
                content = append_upload(state, content, piece).await?;
            }
        }
    }
    if declared.is_some_and(|declared| declared != size) {
        return Err(RouteError::bad(
            "request body length does not match Content-Length",
        ));
    }
    state
        .run_io(move || {
            content.push(&pending).map_err(staging_error)?;
            content.finish().map_err(staging_error)
        })
        .await
}

async fn append_upload(
    state: &RouteState,
    mut content: payload::Payload,
    bytes: Bytes,
) -> HttpResult<payload::Payload> {
    state
        .run_io(move || {
            content.push(&bytes).map_err(staging_error)?;
            Ok(content)
        })
        .await
}

fn staging_error(error: io::Error) -> RouteError {
    tracing::warn!(%error, "could not stage session upload");
    RouteError::new(
        StatusCode::SERVICE_UNAVAILABLE,
        "could not stage session upload",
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
    let limit = upload_config(&*state.config, "files", "max_bytes", 67_108_864)?;
    let declared = declared_size(&request);
    if let Some(size) = declared.filter(|&size| size > limit) {
        return Err(size_error(size, limit, "file", "files"));
    }
    let data = stage_upload(&state, request, declared).await?;
    recheck_resources(&state, &session_id, &initial, &cancel).await?;
    if data.is_empty() {
        return Err(RouteError::bad("empty request body: expected file bytes"));
    }
    // The HTTP request keeps its initial generation while the body is in flight.
    let snapshot = state.config.latest_snapshot()?;
    let limit = setting(snapshot.effective(), "files", "max_bytes", 67_108_864);
    if data.len() as u64 > limit {
        return Err(size_error(data.len() as u64, limit, "file", "files"));
    }
    let file = crate::platform::default_executor::run(&cancel, move |active| async move {
        initial.files.write_file(&name, data, &active).await
    })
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
    let limit = upload_config(&*state.config, "images", "max_bytes", 4_718_592)?;
    let declared = declared_size(&request);
    if let Some(size) = declared.filter(|&size| size > limit) {
        return Err(size_error(size, limit, "image", "images"));
    }
    let data = stage_upload(&state, request, declared).await?;
    recheck_resources(&state, &session_id, &initial, &cancel).await?;
    let snapshot = state.config.latest_snapshot()?;
    let limit = setting(snapshot.effective(), "images", "max_bytes", 4_718_592);
    let edge = setting(snapshot.effective(), "images", "max_edge", 8000);
    if data.len() as u64 > limit {
        return Err(size_error(data.len() as u64, limit, "image", "images"));
    }
    let (media, data) = state
        .run_io(move || {
            let media = media::upload_ref(&data, name, edge)?;
            Ok((media, data))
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
    let path = session
        .files
        .path(&id, &cancel)
        .await
        .map_err(upload_write_error)?;
    let path = match path {
        Some(path) => Some(path),
        None => {
            if !session
                .files
                .media_exists(&id, &cancel)
                .await
                .map_err(upload_write_error)?
            {
                return Err(RouteError::missing("media not found"));
            }
            session
                .files
                .path(&id, &cancel)
                .await
                .map_err(upload_write_error)?
        }
    };
    let task = state.host.admit()?;
    let (mime, len, body) = if let Some(path) = path {
        let opened = path.clone();
        let (file, len, mime, task) = state
            .run_io(move || {
                let (file, len, mime) = open_media(&opened)?;
                Ok((file, len, mime, task))
            })
            .await?;
        if session
            .files
            .path(&id, &cancel)
            .await
            .map_err(upload_write_error)?
            .as_deref()
            != Some(path.as_path())
        {
            return Err(RouteError::missing("media not found"));
        }
        (mime, len, workspace::asset_body(file, len, task))
    } else {
        let data = session
            .files
            .read(&id, &cancel)
            .await
            .map_err(upload_write_error)?
            .ok_or_else(|| RouteError::missing("media not found"))?;
        let mime = media::mime(&data).unwrap_or("application/octet-stream");
        let len = data.len();
        let body = Body::from_stream(async_stream::stream! {
            let _task = task;
            for start in (0..len).step_by(UPLOAD_CHUNK) {
                yield Ok::<_, io::Error>(data.slice(start..(start + UPLOAD_CHUNK).min(len)));
            }
        });
        (mime, len as u64, body)
    };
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

fn open_media(path: &Path) -> HttpResult<(File, u64, &'static str)> {
    let error = |error: io::Error| {
        if error.kind() == io::ErrorKind::NotFound {
            RouteError::missing("media not found")
        } else {
            RouteError::new(
                StatusCode::SERVICE_UNAVAILABLE,
                format!("storage I/O: {error}"),
            )
        }
    };
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let mut file = options.open(path).map_err(error)?;
    let meta = file.metadata().map_err(error)?;
    if !meta.is_file() {
        return Err(RouteError::new(
            StatusCode::CONFLICT,
            "storage entry is not a regular file",
        ));
    }
    let mut head = [0; 12];
    let head_len = meta.len().min(head.len() as u64) as usize;
    file.read_exact(&mut head[..head_len]).map_err(error)?;
    file.rewind().map_err(error)?;
    Ok((
        file,
        meta.len(),
        media::mime(&head[..head_len]).unwrap_or("application/octet-stream"),
    ))
}
