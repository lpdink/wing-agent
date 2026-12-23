use std::sync::Arc;

use axum::{
    Json, Router,
    body::Bytes,
    extract::{FromRequest, Path, Request, State, rejection::BytesRejection},
    http::{StatusCode, header::CONTENT_TYPE},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use indexmap::IndexMap;
use serde_json::{Value, json, value::RawValue};
use tokio::sync::Semaphore;

use crate::boundary::{
    CancellationToken, Document, ErrorKind, GatewayError, services::MemoryAccess,
};

use super::{
    ReadCounters, StorageFailure, failure,
    request::{BROWSE_FIELDS, ID_ERROR},
};

/// Registers Memory's public routes. Gateway authentication and setup guards belong to S0.
pub fn routes(memory: Arc<dyn MemoryAccess>) -> Router<()> {
    observed_routes(memory, None)
}

#[derive(Clone)]
struct MemoryRoutes {
    port: Arc<dyn MemoryAccess>,
    counters: Option<Arc<ReadCounters>>,
    bodies: Arc<Semaphore>,
}

impl MemoryRoutes {
    async fn query(&self, options: Document, detail: bool) -> Result<Document, GatewayError> {
        let response = self.port.query(options, &CancellationToken::new()).await?;
        if let Some(counters) = &self.counters {
            counters.record(&response, detail);
        }
        Ok(response)
    }
}

pub(in crate::services) fn observed_routes(
    port: Arc<dyn MemoryAccess>,
    counters: Option<Arc<ReadCounters>>,
) -> Router<()> {
    Router::new()
        .route("/api/memory", post(create))
        .route(
            "/api/memory/list",
            post(list)
                .get(invalid_static_id)
                .patch(invalid_static_patch)
                .delete(invalid_static_id),
        )
        .route(
            "/api/memory/search",
            post(search)
                .get(invalid_static_id)
                .patch(invalid_static_patch)
                .delete(invalid_static_id),
        )
        .route(
            "/api/memory/{id}",
            get(get_one).patch(update).delete(delete),
        )
        .with_state(MemoryRoutes {
            port,
            counters,
            bodies: Arc::new(Semaphore::new(BODY_CAPACITY)),
        })
}

struct HttpError(StatusCode, &'static str, String);

impl HttpError {
    fn validation(detail: impl Into<String>) -> Self {
        Self(
            StatusCode::UNPROCESSABLE_ENTITY,
            "validation_error",
            detail.into(),
        )
    }
}

impl IntoResponse for HttpError {
    fn into_response(self) -> Response {
        (self.0, Json(json!({"error": self.1, "detail": self.2}))).into_response()
    }
}

impl From<GatewayError> for HttpError {
    fn from(error: GatewayError) -> Self {
        let (status, code) = match failure(&error) {
            Some(StorageFailure::Busy) => (StatusCode::SERVICE_UNAVAILABLE, "memory_busy"),
            Some(StorageFailure::Schema) => {
                (StatusCode::SERVICE_UNAVAILABLE, "memory_schema_error")
            }
            None => match error.kind {
                ErrorKind::InvalidInput => (StatusCode::BAD_REQUEST, "bad_request"),
                ErrorKind::NotFound => (StatusCode::NOT_FOUND, "not_found"),
                ErrorKind::Conflict => (StatusCode::CONFLICT, "memory_trace_read_only"),
                ErrorKind::WriteUncertain => {
                    (StatusCode::SERVICE_UNAVAILABLE, "memory_write_unconfirmed")
                }
                ErrorKind::TimedOut => (StatusCode::GATEWAY_TIMEOUT, "gateway_timeout"),
                _ => (StatusCode::SERVICE_UNAVAILABLE, "service_unavailable"),
            },
        };
        Self(status, code, error.detail)
    }
}

fn id_field(id: &str) -> Result<i64, HttpError> {
    let unsigned = id.strip_prefix('-').unwrap_or(id);
    if unsigned.is_empty() || !unsigned.bytes().all(|b| b.is_ascii_digit()) {
        return Err(invalid_decimal_id());
    }
    id.parse::<i64>()
        .ok()
        .filter(|&id| id > 0)
        .ok_or_else(|| HttpError(StatusCode::BAD_REQUEST, "bad_request", ID_ERROR.into()))
}

#[derive(Clone, Copy)]
enum Body {
    Create,
    List,
    Search,
    Update,
    Origin,
}

pub(super) const BODY_CAPACITY: usize = 8;
const PYTHON_INTEGER_DIGITS: usize = 4300;

#[derive(Clone, Copy, Default, PartialEq)]
enum PageField {
    #[default]
    Parsed,
    IntegerOverflow,
    Float,
}

#[derive(Default)]
struct Pagination {
    limit: PageField,
    offset: PageField,
}

fn validate_body(body: &Document, shape: Body, page: &Pagination) -> Result<(), HttpError> {
    let required: &[&str] = match shape {
        Body::Create => &["summary", "content"],
        Body::Search => &["text"],
        Body::Origin => &["session_id", "model_name"],
        _ => &[],
    };
    let mut allowed: Vec<&str> = match shape {
        Body::Create => vec!["summary", "content", "origin"],
        Body::List | Body::Search => BROWSE_FIELDS.to_vec(),
        Body::Origin => vec!["session_id", "model_name", "workspace"],
        Body::Update => vec!["summary", "content"],
    };
    if matches!(shape, Body::Search) {
        allowed.push("text");
    }
    let mut issues = Vec::new();
    for &key in &allowed {
        if matches!(key, "limit" | "offset") {
            let field = if key == "limit" {
                page.limit
            } else {
                page.offset
            };
            if field == PageField::Float {
                issues.push("Input should be a valid integer".into());
                continue;
            }
        }
        match body.get(key) {
            None if required.contains(&key) => issues.push("Field required".into()),
            Some(value) if value.is_null() && !required.contains(&key) => {
                issues.push("Value error, omit unused fields".into())
            }
            Some(Value::Object(origin)) if key == "origin" => {
                if let Err(error) = validate_body(origin, Body::Origin, &Pagination::default()) {
                    issues.push(error.2);
                }
            }
            Some(_) if key == "origin" => {
                issues.push("Input should be a valid dictionary or instance of _OriginInput".into())
            }
            Some(Value::Array(sources)) if key == "sources" => {
                for value in sources {
                    if !value.is_string() {
                        issues.push("Input should be a valid string".into());
                    }
                }
            }
            Some(_) if key == "sources" => issues.push("Input should be a valid list".into()),
            Some(value) if matches!(key, "limit" | "offset") => {
                if !value.is_i64() && !value.is_u64() {
                    issues.push("Input should be a valid integer".into());
                }
            }
            Some(value) if !value.is_string() => {
                issues.push("Input should be a valid string".into())
            }
            _ => {}
        }
    }
    for key in body.keys() {
        if !allowed.contains(&key.as_str()) {
            issues.push("Extra inputs are not permitted".into());
        }
    }
    if issues.is_empty() {
        Ok(())
    } else {
        Err(HttpError::validation(issues.join("; ")))
    }
}

async fn body(memory: &MemoryRoutes, request: Request, shape: Body) -> Result<Document, HttpError> {
    let slot = memory.bodies.clone().try_acquire_owned().map_err(|_| {
        HttpError::from(GatewayError::new(
            ErrorKind::Overloaded,
            "Memory request body capacity reached. Retry shortly.",
        ))
    })?;
    let content_type = request
        .headers()
        .get(CONTENT_TYPE)
        .and_then(|value| value.to_str().ok());
    if let Some(media) = content_type.and_then(|value| value.split(';').next()) {
        let media = media.trim().to_ascii_lowercase();
        if media != "application/json"
            && !(media.starts_with("application/") && media.ends_with("+json"))
        {
            return Err(HttpError::validation(
                "Input should be a valid dictionary or object to extract fields from",
            ));
        }
    }
    let bytes = Bytes::from_request(request, &())
        .await
        .map_err(|err: BytesRejection| {
            if err.status() == StatusCode::PAYLOAD_TOO_LARGE {
                HttpError(
                    err.status(),
                    "bad_request",
                    "Memory request body is too large.".into(),
                )
            } else {
                HttpError::validation("There was an error parsing the body")
            }
        })?;
    let cancel = CancellationToken::new();
    let _cancel_on_drop = cancel.clone().drop_guard();
    tokio::task::spawn_blocking(move || {
        let _slot = slot;
        parse_body(&bytes, shape, &cancel)
    })
    .await
    .map_err(|_| HttpError::from(super::unavailable()))?
}

fn check_cancel(cancel: &CancellationToken) -> Result<(), HttpError> {
    if cancel.is_cancelled() {
        Err(super::cancelled().into())
    } else {
        Ok(())
    }
}

fn parse_body(
    bytes: &[u8],
    shape: Body,
    cancel: &CancellationToken,
) -> Result<Document, HttpError> {
    check_cancel(cancel)?;
    if bytes.is_empty() {
        return Err(HttpError::validation("Field required"));
    }
    let raw: &RawValue =
        serde_json::from_slice(bytes).map_err(|_| HttpError::validation("JSON decode error"))?;
    let (mut document, page) = match raw.get().as_bytes()[0] {
        b'{' => parse_object(raw, shape, cancel)?,
        b'n' => return Err(HttpError::validation("Field required")),
        _ => {
            return Err(HttpError::validation(
                "Input should be a valid dictionary or object to extract fields from",
            ));
        }
    };
    check_cancel(cancel)?;
    validate_body(&document, shape, &page)?;
    let limit_overflow = page.limit == PageField::IntegerOverflow;
    let offset_overflow = page.offset == PageField::IntegerOverflow;
    if limit_overflow || offset_overflow {
        super::request::Query::parse_page(&mut document, limit_overflow, offset_overflow)?;
    }
    Ok(document)
}

fn parse_object(
    raw: &RawValue,
    shape: Body,
    cancel: &CancellationToken,
) -> Result<(Document, Pagination), HttpError> {
    let fields: IndexMap<String, &RawValue> =
        serde_json::from_str(raw.get()).map_err(|_| HttpError::validation("JSON decode error"))?;
    let mut pagination = Pagination::default();
    let mut document = Document::new();
    for (key, raw) in fields {
        check_cancel(cancel)?;
        let token = raw.get();
        let digits = token.strip_prefix('-').unwrap_or(token);
        let integer = digits.bytes().all(|byte| byte.is_ascii_digit());
        if integer && digits.len() > PYTHON_INTEGER_DIGITS {
            return Err(HttpError(
                StatusCode::BAD_REQUEST,
                "bad_request",
                "There was an error parsing the body".into(),
            ));
        }
        if matches!(shape, Body::List | Body::Search) && matches!(key.as_str(), "limit" | "offset")
        {
            let flag = if key == "limit" {
                &mut pagination.limit
            } else {
                &mut pagination.offset
            };
            if integer {
                match token.parse::<i64>() {
                    Ok(number) => {
                        document.insert(key, Value::from(number));
                    }
                    Err(_) => *flag = PageField::IntegerOverflow,
                }
                continue;
            }
            if digits.as_bytes().first().is_some_and(u8::is_ascii_digit) {
                *flag = PageField::Float;
                continue;
            }
        }
        let value =
            serde_json::from_str(token).map_err(|_| HttpError::validation("JSON decode error"))?;
        document.insert(key, value);
    }
    Ok((document, pagination))
}

async fn create(
    State(memory): State<MemoryRoutes>,
    request: Request,
) -> Result<(StatusCode, Json<Value>), HttpError> {
    let options = body(&memory, request, Body::Create).await?;
    let created = memory
        .port
        .write("create", options, &CancellationToken::new())
        .await?;
    Ok((StatusCode::CREATED, Json(created)))
}

async fn list(
    State(memory): State<MemoryRoutes>,
    request: Request,
) -> Result<Json<Document>, HttpError> {
    let options = body(&memory, request, Body::List).await?;
    Ok(Json(memory.query(options, false).await?))
}

async fn search(
    State(memory): State<MemoryRoutes>,
    request: Request,
) -> Result<Json<Document>, HttpError> {
    let options = body(&memory, request, Body::Search).await?;
    Ok(Json(memory.query(options, false).await?))
}

fn invalid_decimal_id() -> HttpError {
    HttpError::validation("Value error, use a decimal integer memory ID")
}

async fn invalid_static_id() -> HttpError {
    invalid_decimal_id()
}

async fn invalid_static_patch(State(memory): State<MemoryRoutes>, request: Request) -> HttpError {
    patch_error(
        invalid_decimal_id(),
        body(&memory, request, Body::Update).await.err(),
    )
}

async fn get_one(
    State(memory): State<MemoryRoutes>,
    Path(id): Path<String>,
) -> Result<Json<Document>, HttpError> {
    let options = Document::from_iter([("id".into(), id_field(&id)?.into())]);
    Ok(Json(memory.query(options, true).await?))
}

fn patch_error(path: HttpError, body: Option<HttpError>) -> HttpError {
    match body {
        Some(body)
            if path.0 == StatusCode::UNPROCESSABLE_ENTITY
                && body.0 == StatusCode::UNPROCESSABLE_ENTITY =>
        {
            HttpError::validation(format!("{}; {}", path.2, body.2))
        }
        Some(body) => body,
        None => path,
    }
}

async fn update(
    State(memory): State<MemoryRoutes>,
    Path(id): Path<String>,
    request: Request,
) -> Result<Json<Value>, HttpError> {
    let options = body(&memory, request, Body::Update).await;
    let options = match id_field(&id) {
        Ok(id) => {
            let mut options = options?;
            options.insert("id".into(), id.into());
            options
        }
        Err(path) => return Err(patch_error(path, options.err())),
    };
    Ok(Json(
        memory
            .port
            .write("update", options, &CancellationToken::new())
            .await?,
    ))
}

async fn delete(
    State(memory): State<MemoryRoutes>,
    Path(id): Path<String>,
) -> Result<Json<Value>, HttpError> {
    let options = Document::from_iter([("id".into(), id_field(&id)?.into())]);
    let id = memory
        .port
        .write("delete", options, &CancellationToken::new())
        .await?;
    Ok(Json(json!({"id": id})))
}
