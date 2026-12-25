use axum::{
    Json,
    extract::{FromRequest, FromRequestParts, Request},
    http::{HeaderMap, StatusCode, header, request::Parts},
    response::{IntoResponse, Response},
};
use bytes::{Buf, Bytes};
use http_body_util::BodyExt;
use serde::Serialize;
use tokio_util::sync::DropGuard;

use crate::{
    boundary::{CancellationToken, ErrorKind, GatewayError},
    platform::blocking::{self, Jobs},
};

pub(super) type HttpResult<T = Response> = Result<T, HttpError>;

#[derive(Debug)]
pub(super) struct HttpError {
    status: StatusCode,
    code: &'static str,
    detail: String,
}

impl HttpError {
    pub(super) fn new(status: StatusCode, detail: impl Into<String>) -> Self {
        let code = match status {
            StatusCode::BAD_REQUEST => "bad_request",
            StatusCode::FORBIDDEN => "forbidden",
            StatusCode::NOT_FOUND => "not_found",
            StatusCode::METHOD_NOT_ALLOWED => "method_not_allowed",
            StatusCode::UNPROCESSABLE_ENTITY => "validation_error",
            StatusCode::INTERNAL_SERVER_ERROR => "internal_error",
            StatusCode::SERVICE_UNAVAILABLE => "service_unavailable",
            StatusCode::GATEWAY_TIMEOUT => "gateway_timeout",
            _ => "error",
        };
        Self {
            status,
            code,
            detail: detail.into(),
        }
    }

    pub(super) fn bad(detail: impl Into<String>) -> Self {
        Self::new(StatusCode::BAD_REQUEST, detail)
    }

    pub(super) fn validation(detail: impl Into<String>) -> Self {
        Self::new(StatusCode::UNPROCESSABLE_ENTITY, detail)
    }

    pub(super) fn missing(error: GatewayError, detail: &'static str) -> Self {
        if error.kind == ErrorKind::NotFound {
            return Self::new(StatusCode::NOT_FOUND, detail);
        }
        error.into()
    }

    pub(super) fn missing_session(error: GatewayError) -> Self {
        Self::missing(error, "session not found")
    }

    pub(super) fn session_read(error: GatewayError) -> Self {
        if Self::symbolic_session(&error) {
            return Self::new(StatusCode::NOT_FOUND, "session not found");
        }
        Self::missing_session(error)
    }

    fn symbolic_session(error: &GatewayError) -> bool {
        error.kind == ErrorKind::Conflict
            && error.detail == "storage directory is occupied by a symbolic link"
    }

    pub(super) fn compact(error: GatewayError) -> Self {
        let mut response = Self::missing_session(error);
        if response.status == StatusCode::INTERNAL_SERVER_ERROR {
            response.detail = "compact failed".into();
        }
        response
    }

    pub(super) fn list_read(error: GatewayError) -> Self {
        match error.kind {
            ErrorKind::Unavailable | ErrorKind::Overloaded | ErrorKind::Conflict => {
                tracing::warn!(kind = ?error.kind, "Session list is temporarily unavailable");
                Self::new(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "session list temporarily unavailable",
                )
            }
            _ => error.into(),
        }
    }

    pub(super) fn create(error: GatewayError) -> Self {
        let occupied_entry = Self::symbolic_session(&error)
            || (error.kind == ErrorKind::Conflict
                && error.detail == "storage directory is occupied by a non-directory entry");
        let denied = error.kind == ErrorKind::Unavailable
            && error
                .source
                .as_ref()
                .and_then(|source| source.downcast_ref::<std::io::Error>())
                .is_some_and(|cause| cause.kind() == std::io::ErrorKind::PermissionDenied);
        if occupied_entry || denied {
            tracing::warn!(kind = ?error.kind, "Session storage rejected creation");
            return Self::new(StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error");
        }
        error.into()
    }

    pub(super) fn connection(error: GatewayError) -> Self {
        match error.kind {
            ErrorKind::NotFound | ErrorKind::Cancelled | ErrorKind::Conflict => {
                Self::bad("client not connected")
            }
            _ => error.into(),
        }
    }

    pub(super) fn invalidated() -> Self {
        Self::new(StatusCode::CONFLICT, "session list snapshot invalidated")
    }
}

impl From<GatewayError> for HttpError {
    fn from(error: GatewayError) -> Self {
        let status = match error.kind {
            ErrorKind::InvalidInput => StatusCode::BAD_REQUEST,
            ErrorKind::NotFound | ErrorKind::SessionArchived => StatusCode::NOT_FOUND,
            ErrorKind::Forbidden => StatusCode::FORBIDDEN,
            ErrorKind::Conflict => StatusCode::CONFLICT,
            ErrorKind::Overloaded
            | ErrorKind::Unavailable
            | ErrorKind::Lagged
            | ErrorKind::Cancelled => StatusCode::SERVICE_UNAVAILABLE,
            ErrorKind::TimedOut => StatusCode::GATEWAY_TIMEOUT,
            ErrorKind::WriteUncertain
            | ErrorKind::HistoryChanged
            | ErrorKind::HistoryShrank
            | ErrorKind::HistoryTooLarge
            | ErrorKind::Internal => {
                tracing::error!(kind = ?error.kind, "Session HTTP operation failed");
                StatusCode::INTERNAL_SERVER_ERROR
            }
        };
        let mut response = if status == StatusCode::INTERNAL_SERVER_ERROR {
            Self::new(status, "Internal Server Error")
        } else {
            Self::new(status, error.detail)
        };
        if error.kind == ErrorKind::SessionArchived {
            response.code = "session_archived";
        }
        response
    }
}

impl IntoResponse for HttpError {
    fn into_response(self) -> Response {
        (
            self.status,
            Json(serde_json::json!({"error": self.code, "detail": self.detail})),
        )
            .into_response()
    }
}

pub(super) async fn method_not_allowed() -> HttpError {
    HttpError::new(StatusCode::METHOD_NOT_ALLOWED, "Method Not Allowed")
}

pub(super) fn ok() -> Response {
    Json(serde_json::json!({"ok": true})).into_response()
}

pub(super) struct RequestCancel {
    pub(super) token: CancellationToken,
    pub(super) jobs: Jobs,
    _guard: DropGuard,
}

impl RequestCancel {
    pub(super) fn check(&self) -> HttpResult<()> {
        if self.token.is_cancelled() {
            return Err(HttpError::new(
                StatusCode::SERVICE_UNAVAILABLE,
                "request cancelled",
            ));
        }
        Ok(())
    }
}

impl<S: Sync> FromRequestParts<S> for RequestCancel {
    type Rejection = HttpError;

    async fn from_request_parts(parts: &mut Parts, _: &S) -> HttpResult<Self> {
        let token = parts
            .extensions
            .get::<CancellationToken>()
            .map_or_else(CancellationToken::new, CancellationToken::child_token);
        let guard = token.clone().drop_guard();
        let request = Self {
            token,
            jobs: parts.extensions.get::<Jobs>().cloned().unwrap_or_default(),
            _guard: guard,
        };
        request.check()?;
        Ok(request)
    }
}

pub(super) struct ClientId(pub(super) String);

impl<S: Sync> FromRequestParts<S> for ClientId {
    type Rejection = HttpError;

    async fn from_request_parts(parts: &mut Parts, _: &S) -> HttpResult<Self> {
        let raw = parts
            .headers
            .get("x-client-id")
            .ok_or_else(|| HttpError::bad("missing X-Client-Id header"))?;
        let id = raw
            .to_str()
            .map_err(|_| HttpError::bad("client not connected"))?;
        Ok(Self(id.to_owned()))
    }
}

pub(super) struct Body<T>(pub(super) T);

fn is_json(headers: &HeaderMap) -> bool {
    headers.get(header::CONTENT_TYPE).is_some_and(|header| {
        header
            .to_str()
            .ok()
            .and_then(|value| value.split(';').next())
            .is_some_and(|mime| {
                let mime = mime.trim().to_ascii_lowercase();
                mime.strip_prefix("application/")
                    .is_some_and(|subtype| subtype == "json" || subtype.ends_with("+json"))
            })
    })
}

pub(super) struct BodyRejection(Box<Response>);

impl From<HttpError> for BodyRejection {
    fn from(error: HttpError) -> Self {
        Self(Box::new(error.into_response()))
    }
}

impl IntoResponse for BodyRejection {
    fn into_response(self) -> Response {
        *self.0
    }
}

impl<T: super::dto::Input + Send + 'static, S: Sync> FromRequest<S> for Body<T> {
    type Rejection = BodyRejection;

    async fn from_request(request: Request, _: &S) -> Result<Self, Self::Rejection> {
        let json = is_json(request.headers());
        let jobs = request
            .extensions()
            .get::<Jobs>()
            .cloned()
            .unwrap_or_default();
        let collected = request
            .into_body()
            .collect()
            .await
            .map_err(|_| HttpError::bad("There was an error parsing the body"))?;
        offload(&jobs, move || {
            extract_json(collected.aggregate(), json).map_err(BodyRejection::from)
        })
        .await?
    }
}

fn extract_json<T: super::dto::Input>(mut body: impl Buf, json: bool) -> HttpResult<Body<T>> {
    let size = body.remaining();
    if size == 0 {
        return Err(HttpError::validation("Field required"));
    }
    if !json {
        return Err(HttpError::validation(
            "Input should be a valid dictionary or object to extract fields from",
        ));
    }
    super::dto::decode(&body.copy_to_bytes(size)).map(Body)
}

pub(super) async fn offload<T: Send + 'static>(
    jobs: &Jobs,
    task: impl FnOnce() -> T + Send + 'static,
) -> HttpResult<T> {
    blocking::spawn(jobs.0.token(), task)
        .await
        .map_err(|error| {
            tracing::error!(%error, "Session encoding task failed");
            HttpError::new(StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error")
        })
}

pub(super) fn encode(value: &impl Serialize) -> HttpResult<Vec<u8>> {
    serde_json::to_vec(value).map_err(|error| {
        tracing::error!(%error, "Session response could not be encoded");
        HttpError::new(StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error")
    })
}

pub(super) async fn json(jobs: &Jobs, value: impl Serialize + Send + 'static) -> HttpResult {
    Ok(respond(offload(jobs, move || encode(&value)).await??))
}

pub(super) async fn history_json(
    jobs: &Jobs,
    value: crate::boundary::storage::HistoryRecord,
) -> HttpResult {
    let response = offload(jobs, move || {
        if !crate::boundary::json::history_is_utf8(&value) {
            tracing::error!("Session response contains an unpaired surrogate");
            return Err(HttpError::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Internal Server Error",
            ));
        }
        if let Some(messages) = value.get("messages").and_then(serde_json::Value::as_array) {
            super::history_wire::check_messages(messages, super::history_wire::HTTP_ARGUMENT_DEPTH)
                .map_err(|error| {
                    tracing::error!(%error, "Session response could not be encoded");
                    HttpError::new(StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error")
                })?;
        }
        encode(&value)
    })
    .await??;
    Ok(respond(response))
}

pub(super) fn respond(bytes: Vec<u8>) -> Response {
    (
        [(header::CONTENT_TYPE, "application/json")],
        Bytes::from(bytes),
    )
        .into_response()
}
